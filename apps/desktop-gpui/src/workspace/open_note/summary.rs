//! The summary states of shipping's `Enhanced` view and its summary tab: Generate summary,
//! AI setup, streaming, generation errors, and the template picker with Regenerate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use desktop_runtime::{CancellationToken, DocumentId, Result, RuntimeHandle, SessionId};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, Focusable, FontWeight, HighlightStyle, Hsla,
    MouseButton, SharedString, StyledText, Window, div, prelude::*, px, rgb,
};
use serde_json::{Value, json};

use super::{NoteEvent, NoteView, icon, neutral};
use crate::ui::a11y::Accessible;
use crate::{
    contracts::{ProductRoute, WorkspaceEvent},
    meeting::{
        ai::StreamObserver, ai_view::AiViewServices, context, model::failure, widgets::spinner,
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, radius},
    },
    workspace::{
        resource_list::Glyph,
        templates::{Library, Template},
    },
};

/// Shipping's `MIN_WORDS_FOR_SUMMARY` and `MIN_TRANSCRIPT_CHARACTERS_FOR_SUMMARY`.
const MIN_WORDS: usize = 5;
const MIN_CHARACTERS: usize = 160;

/// A summary generating (or failed) for one session.
pub(super) struct SummaryJob {
    /// The summary being replaced; `None` while generation creates one.
    pub(super) document: Option<DocumentId>,
    trigger: SummaryTrigger,
    stream: Arc<Mutex<(String, String)>>,
    pub(super) text: String,
    pub(super) reasoning: bool,
    pub(super) error: Option<String>,
    cancellation: CancellationToken,
}

impl SummaryJob {
    pub(super) fn running(&self) -> bool {
        self.error.is_none()
    }

    pub(super) fn shows(&self, document: &str) -> bool {
        self.document
            .as_ref()
            .is_none_or(|target| target.0.as_ref() == document)
    }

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

impl Drop for SummaryJob {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// The language model chat and summaries use: whether one is set up, and whether it runs on
/// this device (shipping's warm-up tip).
#[derive(Clone, Copy, Default)]
pub(super) struct ModelState {
    pub(super) configured: bool,
    /// Anarlog's hosted model, which needs Pro (shipping's `not_pro`).
    pub(super) hosted: bool,
    pub(super) local: bool,
}

pub(super) fn load_model(runtime: &RuntimeHandle) -> Result<desktop_runtime::Reply<ModelState>> {
    let runtime_for_read = runtime.clone();
    runtime.service(move |_| async move {
        let settings = crate::meeting::config::preferences(&runtime_for_read).await?;
        let provider = settings.text("current_llm_provider");
        let hosted = matches!(provider.as_str(), "anarlog" | "hyprnote");
        let base_url =
            settings.provider(crate::meeting::config::ProviderKind::Llm, &provider)["base_url"]
                .as_str()
                .unwrap_or_default();
        Ok(ModelState {
            configured: settings.value("intelligence_disabled") != &Value::Bool(true)
                && !provider.is_empty()
                && !settings.text("current_llm_model").is_empty(),
            hosted,
            local: crate::meeting::provider::is_local_provider(&provider, base_url),
        })
    })
}

/// Shipping's `getEligibility`: enough transcript to summarize.
fn eligible(words: usize, characters: usize) -> std::result::Result<(), &'static str> {
    if words == 0 {
        Err("No transcript recorded")
    } else if words < MIN_WORDS || characters < MIN_CHARACTERS {
        Err("Not enough transcript recorded to summarize.")
    } else {
        Ok(())
    }
}

/// The session's transcripts, their non-empty words and the words' characters.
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

async fn check_eligible(runtime: &RuntimeHandle, session: SessionId) -> Result<()> {
    let (_, words, characters) = transcript_counts(runtime, session).await?;
    eligible(words, characters).map_err(failure)
}

/// What an uploaded or imported transcript leads to.
#[derive(Debug, PartialEq)]
pub(super) enum AutoSummary {
    Generate,
    Skip,
    /// Shipping's "Summary wasn't generated" warning, with its reason.
    TooShort(String),
}

/// Shipping's enhancer after a transcript lands: `queueAutoEnhanceIfSummaryEmpty` after audio
/// (`if_empty`) and `enhance` after a subtitle import. Without a usable model, or (`if_empty`)
/// with a summary that has content, nothing is generated.
pub(super) async fn auto_summary(
    runtime: &RuntimeHandle,
    session: SessionId,
    if_empty: bool,
    pro: bool,
) -> Result<AutoSummary> {
    let model = load_model(runtime)?.receive().await?;
    if !model.configured || (model.hosted && !pro) {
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
    // Shipping's `getSummaryEligibility` reasons.
    Ok(if transcripts == 0 || words == 0 {
        AutoSummary::Skip
    } else if words < MIN_WORDS {
        AutoSummary::TooShort(format!(
            "Not enough words recorded ({words}/{MIN_WORDS} minimum)"
        ))
    } else if characters < MIN_CHARACTERS {
        AutoSummary::TooShort(format!(
            "Transcript too short to summarize ({characters}/{MIN_CHARACTERS} characters minimum)"
        ))
    } else {
        AutoSummary::Generate
    })
}

/// Shipping's `getEnhancedNoteTitle`: the template's title, else a meaningful stored title.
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

/// One template picker row: Auto (`None`) or a template.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PickerItem {
    pub(super) id: Option<Arc<str>>,
    pub(super) title: Arc<str>,
    pub(super) glyph: Glyph,
    pub(super) favorite: bool,
}

/// Shipping's picker order: Auto, favorites by pin order, then the rest by title; a search
/// filters templates by title, description, category and tags.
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

/// The template picker open under the active summary tab.
pub(super) struct TemplatePicker {
    pub(super) search: gpui::Entity<TextInput>,
    _subscription: gpui::Subscription,
}

/// Markdown blocks as the summary streams, set like the note's typography, with the blank
/// line the saved summary puts before each heading that follows content.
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

/// `**bold**` runs, set semibold like the editor's bold mark.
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

fn pulse(element: impl IntoElement + 'static, id: &'static str) -> impl IntoElement {
    div().child(element).with_animation(
        id,
        Animation::new(Duration::from_secs(2)).repeat(),
        |view, delta| view.opacity(0.5 + 0.5 * (delta * std::f32::consts::TAU).cos().abs()),
    )
}

/// A shadcn `Button`.
fn button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    small: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .rounded(radius::FULL)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .font_weight(crate::ui::theme::MEDIUM)
        .cursor_pointer()
        .a11y_button(label)
        .map(|button| {
            if small {
                button.h_7().px_3().text_xs().line_height(px(16.))
            } else {
                button.h_9().px_4().text_sm().line_height(px(20.))
            }
        })
        .map(|button| {
            if primary {
                button
                    .bg(colors.primary)
                    .text_color(colors.primary_foreground)
                    .shadow_xs()
                    .hover(move |style| style.bg(colors.primary.opacity(0.9)))
            } else {
                button
                    .border_1()
                    .border_color(colors.input)
                    .bg(colors.background)
                    .text_color(colors.foreground)
                    .shadow_xs()
                    .hover(move |style| style.bg(colors.accent))
            }
        })
        .child(label)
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
    },
}

#[derive(Clone, Copy)]
enum SummaryTrigger {
    Manual,
    Auto { if_empty: bool },
}

enum SummaryOutcome {
    Completed { document: DocumentId, title: String },
    Skipped,
}

/// Summary generations by session, scoped to the app so closing a standalone note window does
/// not cancel in-flight generation or drop its completion notification and workflows.
#[derive(Default)]
pub struct SummaryJobs {
    jobs: HashMap<SessionId, SummaryJob>,
    poll: Option<gpui::Task<()>>,
}

impl gpui::EventEmitter<SummaryEvent> for SummaryJobs {}

impl SummaryJobs {
    pub fn global(cx: &mut gpui::App) -> gpui::Entity<Self> {
        if let Some(global) = cx.try_global::<SummaryJobsGlobal>() {
            return global.0.clone();
        }
        let jobs = cx.new(|_| Self::default());
        cx.set_global(SummaryJobsGlobal(jobs.clone()));
        jobs
    }

    pub fn try_global(cx: &gpui::App) -> Option<gpui::Entity<Self>> {
        cx.try_global::<SummaryJobsGlobal>()
            .map(|global| global.0.clone())
    }

    pub(super) fn job(&self, session: &SessionId) -> Option<&SummaryJob> {
        self.jobs.get(session)
    }

    #[cfg(test)]
    pub(crate) fn has_job(&self, session: &SessionId) -> bool {
        self.jobs.contains_key(session)
    }

    fn take_error_target(
        &mut self,
        session: &SessionId,
        cx: &mut Context<Self>,
    ) -> Option<(Option<DocumentId>, SummaryTrigger)> {
        if self.jobs.get(session).is_some_and(SummaryJob::running) {
            return None;
        }
        let target = self
            .jobs
            .remove(session)
            .map(|job| (job.document.clone(), job.trigger));
        cx.notify();
        target
    }

    fn generate(
        &mut self,
        runtime: RuntimeHandle,
        session: SessionId,
        target: Option<DocumentId>,
        template: Option<Option<String>>,
        trigger: SummaryTrigger,
        cx: &mut Context<Self>,
    ) {
        if self.jobs.get(&session).is_some_and(SummaryJob::running) {
            return;
        }
        let is_auto = matches!(trigger, SummaryTrigger::Auto { .. });
        let if_empty = matches!(trigger, SummaryTrigger::Auto { if_empty: true });
        let stream = Arc::new(Mutex::new((String::new(), String::new())));
        let cancellation = CancellationToken::new();
        let mut job = SummaryJob {
            document: target.clone(),
            trigger,
            stream: stream.clone(),
            text: String::new(),
            reasoning: false,
            error: None,
            cancellation: cancellation.clone(),
        };
        let Some(services) = cx.try_global::<AiViewServices>().cloned() else {
            job.error = Some("Summary generation is not ready yet.".into());
            self.jobs.insert(session, job);
            cx.notify();
            return;
        };
        let observer: StreamObserver = Arc::new(move |update| {
            if let Ok(mut stream) = stream.lock() {
                stream.0.push_str(&update.text);
                stream.1.push_str(&update.reasoning);
            }
        });
        let ai = services.ai.clone();
        let id = session.clone();
        let queue = services.ai.enqueue(Box::pin(async move {
            check_eligible(&runtime, id.clone()).await?;
            let Some((base, context)) =
                context::load_summary(&runtime, id.clone(), target, template, if_empty).await?
            else {
                return Ok(SummaryOutcome::Skipped);
            };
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
            let result = ai.summarize(base, context, cancellation, observer).await;
            crate::meeting::ai::record_enhancement_result(
                is_auto,
                &provider,
                &model,
                used_template,
                &result,
            );
            let saved = result?;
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
            })
        }));
        self.jobs.insert(session.clone(), job);
        self.poll_jobs(cx);
        cx.spawn(async move |this, cx| {
            let result = match queue {
                Ok(reply) => reply.await.map_err(failure).and_then(|result| result),
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(SummaryOutcome::Completed { document, title }) => {
                        this.jobs.remove(&session);
                        cx.emit(SummaryEvent::Completed {
                            session,
                            document,
                            title,
                        });
                    }
                    Ok(SummaryOutcome::Skipped) | Err(desktop_runtime::ServiceError::Cancelled) => {
                        this.jobs.remove(&session);
                    }
                    Err(error) => {
                        if let Some(job) = this.jobs.get_mut(&session) {
                            job.error = Some(error.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn claim_auto_summary(
        &mut self,
        runtime: RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        let uploads = crate::meeting::upload::Uploads::global(cx);
        let Some(if_empty) = uploads.update(cx, |uploads, _| uploads.claim_summary(&session))
        else {
            return;
        };
        let pro = crate::product::account::is_pro(cx);
        cx.spawn(async move |this, cx| {
            let decision = auto_summary(&runtime, session.clone(), if_empty, pro).await;
            let _ = this.update(cx, |this, cx| match decision {
                Ok(AutoSummary::Generate) => {
                    this.generate(
                        runtime,
                        session.clone(),
                        None,
                        None,
                        SummaryTrigger::Auto { if_empty },
                        cx,
                    );
                    cx.emit(SummaryEvent::AutoStarted(session));
                }
                Ok(AutoSummary::TooShort(reason)) => crate::application::toasts::show(
                    crate::application::toasts::Toast::warning("Summary wasn't generated")
                        .id(format!("auto-summary-too-short-{}", session.0))
                        .description(reason),
                    cx,
                ),
                Ok(AutoSummary::Skip) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Copies streamed text into running jobs at about 30 fps while any runs.
    fn poll_jobs(&mut self, cx: &mut Context<Self>) {
        if self.poll.is_some() {
            return;
        }
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let running = this.update(cx, |this, cx| {
                    let mut changed = false;
                    for job in this.jobs.values_mut().filter(|job| job.running()) {
                        changed |= job.pull();
                    }
                    if changed {
                        cx.notify();
                    }
                    let running = this.jobs.values().any(SummaryJob::running);
                    if !running {
                        this.poll = None;
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        }));
    }
}

impl NoteView {
    /// Shipping's enhancer `enhance`: generates into `target` (or a new summary) with
    /// `template` (`Some(None)` is Auto; `None` keeps shipping's template order).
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
        // A clean editor of the summary being replaced reopens on the generated revision.
        if let Some(target) = &target
            && self
                .summary_editors
                .get(target)
                .is_some_and(|summary| !summary.editor.read(cx).is_dirty())
        {
            self.summary_editors.remove(target);
        }
        let runtime = self.runtime.clone();
        SummaryJobs::global(cx).update(cx, |jobs, cx| {
            jobs.generate(runtime, session, target, template, trigger, cx);
        });
    }

    /// Shipping's summary after an upload, re-transcription or transcript import.
    pub(super) fn transcribed(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        SummaryJobs::global(cx).update(cx, |jobs, cx| {
            jobs.claim_auto_summary(runtime, session, cx);
        });
    }

    pub(super) fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = crate::i18n::t("Search templates...", cx);
        let search = cx.new(|cx| TextInput::new(placeholder, cx).inline());
        let subscription = cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Submitted => {
                let query = this.picker_query(cx);
                if let Some(item) = picker_items_for_locale(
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

    fn choose_template(&mut self, template: Option<Arc<str>>, cx: &mut Context<Self>) {
        self.picker = None;
        if let Some(NoteTabTarget(document)) = self.active_summary_document() {
            self.generate_summary(document, Some(template.map(|id| id.to_string())), cx);
        }
        cx.notify();
    }

    /// The summary document behind the active tab; `None` inside for the not-yet-created one.
    fn active_summary_document(&self) -> Option<NoteTabTarget> {
        let tabs = self.tabs();
        match super::current_tab(
            self.view.as_ref(),
            self.mode == crate::meeting::live::SessionMode::Active,
            &tabs,
        ) {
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

    /// Regenerates the active summary with the template it used (shipping's `onRegenerate`).
    pub(super) fn regenerate(&mut self, cx: &mut Context<Self>) {
        self.picker = None;
        if let Some(NoteTabTarget(document)) = self.active_summary_document() {
            self.generate_summary(document, None, cx);
        }
    }

    /// The summary body for a tab without an editor: generating, failed, set-up or empty.
    pub(super) fn summary_state(
        &mut self,
        document: Option<&DocumentId>,
        has_content: bool,
        title: &str,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.current.as_ref()?.summary.id.clone();
        if let Some(jobs) = SummaryJobs::try_global(cx)
            && let Some(job) = jobs
                .read(cx)
                .job(&session)
                .filter(|job| document.is_none_or(|document| job.shows(&document.0)))
        {
            return Some(match &job.error {
                Some(error) => self.enhance_error(error.clone(), colors, cx),
                None => self.streaming(job, title, colors, cx),
            });
        }
        // Shipping's `shouldShowEmptySummaryConfigError`.
        let pro = crate::product::account::is_pro(cx);
        let config_error = self
            .model
            .is_some_and(|model| !model.configured || (model.hosted && !pro));
        match document {
            None if config_error => Some(self.config_error(colors, cx)),
            None => Some(self.generate_screen(colors, cx)),
            Some(_) if config_error && !has_content => Some(self.config_error(colors, cx)),
            Some(_) => None,
        }
    }

    /// Shipping's `EmptySummary`.
    fn generate_screen(&self, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let label = crate::i18n::t_resolved("Generate summary", cx);
        centered()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .px_6()
            .child(
                button("generate-summary", label.text, true, false, colors)
                    .a11y_language(label.locale)
                    .on_click(cx.listener(|this, _, _, cx| this.generate_summary(None, None, cx))),
            )
            .into_any_element()
    }

    /// Shipping's `ConfigError`.
    fn config_error(&self, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let heading = crate::i18n::t_resolved("Set up AI summaries", cx);
        let description = crate::i18n::t_resolved(
            "Start a Pro trial or add your own LLM API key to generate a summary from this transcript.",
            cx,
        );
        let get_pro = crate::i18n::t_resolved("Get Pro", cx);
        let add_key = crate::i18n::t_resolved("Add API key", cx);
        centered()
            // `min-h-[400px]` inside the padded scroll box.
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
                        button("summary-get-pro", get_pro.text, true, false, colors)
                            .a11y_language(get_pro.locale)
                            .shadow_none()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(WorkspaceEvent::Product(ProductRoute::Billing))
                            })),
                    )
                    .child(
                        button("summary-api-key", add_key.text, false, false, colors)
                            .a11y_language(add_key.locale)
                            .shadow_none()
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(WorkspaceEvent::Product(ProductRoute::Intelligence))
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Shipping's `EnhanceError`.
    fn enhance_error(&self, error: String, colors: Theme, cx: &mut Context<Self>) -> AnyElement {
        let failed = crate::i18n::t_resolved("Summary generation failed", cx);
        let retry = crate::i18n::t_resolved("Retry", cx);
        centered()
            // `min-h-[400px]` inside the padded scroll box.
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
                            .aria_description(error.clone())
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
                            .child(error),
                    ),
            )
            .child(
                button("summary-retry", retry.text, true, true, colors)
                    .a11y_language(retry.locale)
                    .child(icon(
                        "editor/RefreshIcon.svg",
                        16.,
                        colors.primary_foreground,
                    ))
                    .flex_row_reverse()
                    .on_click(cx.listener(|this, _, _, cx| {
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
                        this.generate_summary_with_trigger(session, target, None, trigger, cx);
                    })),
            )
            .into_any_element()
    }

    /// Shipping's `StreamingView`.
    fn streaming(
        &self,
        job: &SummaryJob,
        title: &str,
        colors: Theme,
        cx: &gpui::App,
    ) -> AnyElement {
        let local = self.model.is_some_and(|model| model.local);
        let frame = div().px_3().pt_2().pb_2();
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
            return frame
                .flex()
                .flex_col()
                .gap(px(2.))
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(pulse(
                    div().line_height(px(20.)).child(status),
                    "summary-status",
                ))
                .child(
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
                        .child(tip),
                )
                .into_any_element();
        }
        frame
            .child(
                div()
                    .mb_4()
                    .min_h(px(30.))
                    .text_size(px(24.))
                    .line_height(px(30.))
                    .font_weight(FontWeight::BOLD)
                    .map(|view| {
                        if title.trim().is_empty() {
                            view.child(pulse(
                                div()
                                    .text_color(colors.muted_foreground.opacity(0.6))
                                    .child(crate::i18n::t("Generating title...", cx)),
                                "summary-title",
                            ))
                        } else {
                            view.text_color(colors.foreground)
                                .child(SharedString::from(title.trim().to_owned()))
                        }
                    }),
            )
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
            )
            .into_any_element()
    }

    /// Shipping's `TemplatePickerPopover`, under the active summary tab.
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
                .a11y_menu_check(item.title.to_string(), is_used)
                .h_8()
                .flex_shrink_0()
                .w_full()
                .px_3()
                .rounded(radius::FULL)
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
                                            this.regenerate(cx)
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
                    .rounded(radius::FULL)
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
        let templates_label = crate::i18n::t_resolved("Templates", cx);
        let clear_search = crate::i18n::t_resolved("Clear search", cx);
        let see_all = crate::i18n::t_resolved("See all templates", cx);
        Some(
            div()
                .id("summary-template-picker")
                .a11y_group(gpui::Role::Menu, templates_label.text)
                .a11y_language(templates_label.locale)
                .w(px(320.))
                .occlude()
                .p(px(2.))
                .pb_0()
                .rounded(radius::XL)
                .overflow_hidden()
                .border_1()
                .border_color(colors.app_floating_border)
                .bg(colors.app_floating_chrome)
                .shadow_lg()
                .text_color(colors.popover_foreground)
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
                    div()
                        .flex()
                        .flex_col()
                        .rounded(radius::LG)
                        .overflow_hidden()
                        .border_1()
                        .border_color(colors.app_floating_border)
                        .bg(colors.app_floating_panel)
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
                                .p_1()
                                .flex()
                                .flex_col()
                                .children(rows),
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

    /// The summary tab's leading glyph: a spinner while generating, else the template's icon.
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
            icon("editor/SparkleIcon.svg", 16., color).into_any_element()
        }
    }

    pub(super) fn error_color(&self, colors: Theme) -> Hsla {
        neutral(colors, 0xdc2626, 0xf87171)
    }
}

struct NoteTabTarget(Option<DocumentId>);

/// A screen centered in the note's scroll box, which pads `pt-2 pb-24`.
fn centered() -> gpui::Div {
    div().size_full().pt_2().pb(px(96.))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "INSERT INTO sessions(id,title) VALUES ('s','Sync'),('short','Short')",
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
        // Without a language model nothing is generated.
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
            AutoSummary::TooShort("Not enough words recorded (3/5 minimum)".into())
        );
        // A summary with content stays after audio, while an imported transcript regenerates.
        sql("INSERT INTO session_documents(id,session_id,kind,body) VALUES ('d','s','summary','Shipped')", vec![]).await;
        assert_eq!(
            decide(session.clone(), true).await.unwrap(),
            AutoSummary::Skip
        );
        // An attachment-only summary (even with a synthesized H1 title) also stays preserved.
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
            cx.read(|cx| jobs.read(cx).job(&session).is_some_and(SummaryJob::running))
        });

        // While the auto-summary job waits behind the gate in the AI queue, the user saves
        // their own summary content to the previously empty document.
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
                if let Some(error) = jobs
                    .read(cx)
                    .job(&session)
                    .and_then(|job| job.error.as_deref())
                {
                    panic!("auto-summary skip failed unexpectedly: {error}");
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

        // Retrying a failed capture auto-summary preserves its `if_empty` guard so a synced
        // handwritten summary is still not overwritten.
        let saved_services = cx.update(|cx| cx.remove_global::<AiViewServices>());
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                jobs.generate(
                    runtime.clone(),
                    session.clone(),
                    Some(DocumentId("d".into())),
                    None,
                    SummaryTrigger::Auto { if_empty: true },
                    cx,
                );
            });
        });
        assert!(cx.read(|cx| {
            jobs.read(cx)
                .job(&session)
                .and_then(|job| job.error.as_deref())
                .is_some()
        }));
        cx.update(|cx| {
            cx.set_global(saved_services);
            let (retry_target, retry_trigger) = jobs
                .update(cx, |jobs, cx| jobs.take_error_target(&session, cx))
                .expect("failed job should yield retry target and trigger");
            jobs.update(cx, |jobs, cx| {
                jobs.generate(
                    runtime.clone(),
                    session.clone(),
                    retry_target,
                    None,
                    retry_trigger,
                    cx,
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(error) = jobs
                    .read(cx)
                    .job(&session)
                    .and_then(|job| job.error.as_deref())
                {
                    panic!("auto-summary retry skip failed unexpectedly: {error}");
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

        // Explicit regeneration still replaces the non-empty summary and applies template metadata.
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                jobs.generate(
                    runtime.clone(),
                    session.clone(),
                    Some(DocumentId("d".into())),
                    None,
                    SummaryTrigger::Manual,
                    cx,
                );
            });
        });
        wait_until(cx, |cx| {
            cx.read(|cx| {
                if let Some(error) = jobs
                    .read(cx)
                    .job(&session)
                    .and_then(|job| job.error.as_deref())
                {
                    panic!("explicit regeneration failed unexpectedly: {error}");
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
                        .job(session)
                        .and_then(|job| job.error.as_deref())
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

        // After the saved series template is deleted, auto-summary falls back seamlessly to the
        // standard global default without erroring.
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
}
