pub mod assets;
pub mod composer;
mod dock;
pub mod markdown;
pub mod search;
pub mod state;
pub mod store;
mod tools_view;
mod view;
pub mod voice;

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use desktop_runtime::{
    CancellationToken, DocumentSnapshot, Result, RuntimeHandle, ServiceError, SessionId,
};
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, Subscription, Task, WeakEntity, Window,
};
use serde_json::Value;

use crate::{
    meeting::{
        ai::{ChatSession, Message, Part, Role, StreamObserver, ToolContext},
        ai_view::{AiViewServices, ContextPurpose},
        model::{MAX_TEXT, failure},
    },
    ui::scroll::BottomAnchor,
    workspace::{WorkspaceView, navigation::Route},
};
use composer::{Composer, ComposerEvent, ContextRef};
use search::MentionKind;
use state::{ChatEvent, ChatMode, SentHistory};
use store::{ChatGroup, ChatMessage, Display, ToolPart};
pub use view::{
    HOME_INSET, LiveDock, dock_button, dock_shown, note_width, overlay, overlay_inset,
    reserved_width, right_panel,
};

struct Entry {
    message: ChatMessage,
    blocks: Vec<Vec<markdown::Block>>,
    persisted: bool,
}

impl Entry {
    fn new(message: ChatMessage) -> Self {
        let blocks = message
            .parts
            .iter()
            .filter_map(|part| match part {
                Display::Text(text) => Some(markdown::parse(text)),
                _ => None,
            })
            .collect();
        Self {
            message,
            blocks,
            persisted: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Ready,
    Busy,
    Failed(String),
}

struct Queued {
    id: u64,
    text: String,
    refs: Vec<ContextRef>,
    summary: Option<Arc<str>>,
}

#[derive(Default)]
struct Drafts(VecDeque<(String, Value)>);

impl Drafts {
    const LIMIT: usize = 50;

    fn take(&mut self, key: &str) -> Option<Value> {
        let index = self.0.iter().position(|(draft, _)| draft == key)?;
        self.0.remove(index).map(|(_, doc)| doc)
    }

    fn put(&mut self, key: String, doc: Value) {
        self.take(&key);
        self.0.push_back((key, doc));
        while self.0.len() > Self::LIMIT {
            self.0.pop_front();
        }
    }
}

pub struct ChatView {
    runtime: RuntimeHandle,
    workspace: WeakEntity<WorkspaceView>,
    note: Option<WeakEntity<crate::workspace::NoteView>>,
    mode: ChatMode,
    route: Route,
    context: Option<SessionId>,
    dropped: Vec<ContextRef>,
    group: Option<Arc<str>>,
    draft_key: String,
    drafts: Drafts,
    entries: Vec<Entry>,
    loading: bool,
    stale: bool,
    groups: Vec<ChatGroup>,
    history_open: bool,
    history_transition: Option<(std::time::Instant, f32)>,
    model_configured: Option<bool>,
    hosted_model: bool,
    composer: Entity<Composer>,
    sent: SentHistory,
    phase: Phase,
    run: u64,
    cancel: CancellationToken,
    session: Option<Arc<ChatSession>>,
    queue: Vec<Queued>,
    next_queued: u64,
    pending: Arc<Mutex<(String, String)>>,
    pending_tools: Arc<Mutex<Vec<Part>>>,
    stream_text: String,
    stream_reasoning: String,
    stream_blocks: Vec<markdown::Block>,
    stream_tools: Vec<ToolPart>,
    reviews: futures::channel::mpsc::UnboundedSender<Arc<str>>,
    expanded: HashSet<String>,
    deciding: std::collections::HashMap<Arc<str>, bool>,
    undoing: HashSet<Arc<str>>,
    edit_requests: std::collections::HashMap<String, Arc<str>>,
    carousels: std::collections::HashMap<String, usize>,
    copied: Option<String>,
    pub(crate) markdown: markdown::Interaction,
    right_fraction: f32,
    sidebar_width: f32,
    sidebar_shown: f32,
    revealed_at: Option<std::time::Instant>,
    reveals: u64,
    panel_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    dock: dock::Dock,
    focus_composer: bool,
    voice: voice::VoicePhase,
    toasts: Option<Entity<crate::application::toasts::Toasts>>,
    focus: FocusHandle,
    scroll: BottomAnchor,
    load: CancellationToken,
    _poll: Option<Task<()>>,
    _reviews: Task<()>,
    _subscription: Subscription,
}

impl ChatView {
    pub fn new(
        runtime: RuntimeHandle,
        workspace: WeakEntity<WorkspaceView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = cx.new(|cx| Composer::new(runtime.clone(), cx));
        let subscription = cx.subscribe(&composer, |this, _, event, cx| match event {
            ComposerEvent::Submit => this.submit_draft(cx),
            ComposerEvent::Changed => {
                this.sent.edited();
                cx.notify();
            }
            ComposerEvent::Recall(previous) => this.recall(*previous, cx),
        });
        let (reviews, mut opened) = futures::channel::mpsc::unbounded::<Arc<str>>();
        let review_workspace = workspace.clone();
        let review_runtime = runtime.clone();
        let review_task = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(id) = opened.next().await {
                let Ok((applying, waiting)) = this.update(cx, |this, cx| {
                    let applying = this.edit_proposed(id.clone(), cx);
                    let waiting = cx
                        .try_global::<AiViewServices>()
                        .is_some_and(|services| services.approvals.is_pending(&id));
                    (applying, waiting)
                }) else {
                    break;
                };
                if applying {
                    continue;
                }
                let stored = waiting
                    || matches!(
                        crate::workspace::proposals::load(&review_runtime, id.clone()).await,
                        Ok(Some(proposal)) if proposal.status.as_ref() == "pending"
                    );
                if stored {
                    cx.update(|cx| tools_view::open_review(&review_workspace, id, cx));
                }
            }
        });
        Self {
            runtime,
            workspace,
            note: None,
            mode: ChatMode::FloatingClosed,
            route: Route::Home,
            context: None,
            dropped: Vec::new(),
            group: None,
            draft_key: uuid::Uuid::new_v4().to_string(),
            drafts: Drafts::default(),
            entries: Vec::new(),
            loading: false,
            stale: false,
            groups: Vec::new(),
            history_open: false,
            history_transition: None,
            model_configured: None,
            hosted_model: false,
            composer,
            sent: SentHistory::default(),
            phase: Phase::Ready,
            run: 0,
            cancel: CancellationToken::new(),
            session: None,
            queue: Vec::new(),
            next_queued: 0,
            pending: Arc::default(),
            pending_tools: Arc::default(),
            stream_text: String::new(),
            stream_reasoning: String::new(),
            stream_blocks: Vec::new(),
            stream_tools: Vec::new(),
            reviews,
            expanded: HashSet::new(),
            deciding: Default::default(),
            undoing: HashSet::new(),
            edit_requests: Default::default(),
            carousels: Default::default(),
            copied: None,
            markdown: markdown::Interaction::default(),
            right_fraction: 0.3,
            sidebar_width: 0.,
            sidebar_shown: 0.,
            revealed_at: None,
            reveals: 0,
            panel_bounds: Default::default(),
            dock: Default::default(),
            focus_composer: false,
            voice: voice::VoicePhase::Idle,
            toasts: None,
            focus: cx.focus_handle(),
            scroll: BottomAnchor::new(true),
            load: CancellationToken::new(),
            _poll: None,
            _reviews: review_task,
            _subscription: subscription,
        }
    }

    pub fn set_note(&mut self, note: WeakEntity<crate::workspace::NoteView>) {
        self.note = Some(note);
    }

    pub fn set_toasts(&mut self, toasts: Entity<crate::application::toasts::Toasts>) {
        self.toasts = Some(toasts);
    }

    pub(crate) fn set_sidebar_width(&mut self, width: f32, shown: f32) {
        self.sidebar_width = width;
        self.sidebar_shown = shown;
    }

    pub fn mode(&self) -> ChatMode {
        self.mode
    }

    pub fn is_open(&self) -> bool {
        self.mode.is_open()
    }

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    pub fn event(&mut self, event: ChatEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.mode.next(event);
        if mode == self.mode {
            return;
        }
        let opened = !self.mode.is_open() && mode.is_open();
        self.set_mode(mode, cx);
        if mode.is_open() {
            if opened {
                self.refresh_model(cx);
            }
            self.focus_composer = true;
            window.refresh();
        }
        cx.notify();
    }

    fn set_mode(&mut self, mode: ChatMode, cx: &mut Context<Self>) {
        if mode != self.mode {
            self.history_open = false;
            self.history_transition = None;
            self.markdown.close();
            if !self.mode.is_open() && mode.is_open() {
                self.scroll.pin();
            }
            if mode == ChatMode::FloatingOpen {
                self.revealed_at = Some(std::time::Instant::now());
                self.reveals += 1;
            }
        }
        self.mode = mode;
        if !mode.is_open() {
            self.voice_event(voice::VoiceEvent::Cancel, cx);
        }
    }

    pub fn set_route(&mut self, route: Route, cx: &mut Context<Self>) {
        let mode = self.mode.after_navigation(&self.route, &route);
        self.context = state::context_session(self.context.take(), &route);
        if self.route != route {
            self.dock = dock::Dock::default();
        }
        self.route = route;
        self.set_mode(mode, cx);
        cx.notify();
    }

    fn switch_draft(&mut self, key: String, cx: &mut Context<Self>) {
        let composer = self.composer.read(cx);
        let draft = composer.doc();
        if composer.has_content() {
            self.drafts
                .put(std::mem::replace(&mut self.draft_key, key), draft);
        } else {
            self.draft_key = key;
        }
        let restored = self.drafts.take(&self.draft_key);
        self.composer.update(cx, |composer, cx| match restored {
            Some(doc) => composer.set_doc(&doc, false, cx),
            None => composer.clear(cx),
        });
    }

    pub fn add_dropped_session(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let reference = ContextRef {
            kind: MentionKind::Session,
            id: session.0.to_string(),
        };
        if !self.dropped.contains(&reference) {
            self.dropped.push(reference);
            cx.notify();
        }
    }

    fn pending_refs(&mut self, cx: &mut Context<Self>) -> Vec<ContextRef> {
        let mut refs = std::mem::take(&mut self.dropped);
        for reference in self.composer.read(cx).context_refs() {
            if !refs.contains(&reference) {
                refs.push(reference);
            }
        }
        refs
    }

    pub fn new_chat(&mut self, cx: &mut Context<Self>) {
        self.dropped.clear();
        self.detach_run();
        self.voice_event(voice::VoiceEvent::Cancel, cx);
        self.load.cancel();
        self.loading = false;
        self.group = None;
        self.entries.clear();
        self.set_history_open(false, cx);
        self.scroll.pin();
        self.switch_draft(uuid::Uuid::new_v4().to_string(), cx);
        cx.notify();
    }

    pub fn select_group(&mut self, group: Arc<str>, cx: &mut Context<Self>) {
        self.dropped.clear();
        self.detach_run();
        self.voice_event(voice::VoiceEvent::Cancel, cx);
        self.set_history_open(false, cx);
        self.group = Some(group.clone());
        self.switch_draft(group.to_string(), cx);
        self.entries.clear();
        self.scroll.pin();
        self.load_history(group, cx);
        cx.notify();
    }

    fn load_history(&mut self, group: Arc<str>, cx: &mut Context<Self>) {
        self.load.cancel();
        self.load = CancellationToken::new();
        self.loading = true;
        let load = self.load.clone();
        let reply = store::messages(&self.runtime, group, load.clone());
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                if load.is_cancelled() {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(messages) => {
                        this.entries = messages.into_iter().map(Entry::new).collect();
                        this.scroll.scroll_to_bottom();
                    }
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => this.phase = Phase::Failed(error.to_string()),
                }
                this.send_queued(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn toggle_activity(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_owned());
        }
        cx.notify();
    }

    pub fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.set_history_open(!self.history_open, cx);
    }

    fn history_progress(&self, cx: &gpui::App) -> f32 {
        let target = if self.history_open { 1. } else { 0. };
        let Some((start, from)) = self.history_transition.filter(|_| !cx.reduce_motion()) else {
            return target;
        };
        let elapsed = cx.background_executor().now() - start;
        let duration = if self.history_open { 0.19 } else { 0.15 };
        let t = (elapsed.as_secs_f32() / duration).min(1.);
        target + (from - target) * (1. - t).powi(3)
    }

    fn set_history_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.history_open == open {
            return;
        }
        self.history_transition =
            (!cx.reduce_motion() && !cx.is_test() && !crate::platform::os::reduce_motion())
                .then(|| (cx.background_executor().now(), self.history_progress(cx)));
        self.history_open = open;
        if open {
            self.refresh_groups(cx);
        }
        cx.notify();
    }

    fn refresh_groups(&mut self, cx: &mut Context<Self>) {
        let reply = store::recent_groups(&self.runtime, 50);
        cx.spawn(async move |this, cx| {
            if let Ok(groups) = async { reply?.receive().await }.await {
                let _ = this.update(cx, |this, cx| {
                    this.groups = groups;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn model_ready(&self, cx: &gpui::App) -> Option<bool> {
        self.model_configured.map(|configured| {
            configured && (!self.hosted_model || crate::product::account::is_paid(cx))
        })
    }

    fn refresh_model(&mut self, cx: &mut Context<Self>) {
        let secret = cx
            .try_global::<crate::meeting::config::ProviderServices>()
            .map(|providers| providers.secret.clone());
        let reply = store::model_status(&self.runtime, secret);
        cx.spawn(async move |this, cx| {
            let (configured, hosted) = async { reply?.receive().await }
                .await
                .unwrap_or((false, false));
            let _ = this.update(cx, |this, cx| {
                this.model_configured = Some(configured);
                this.hosted_model = hosted;
                cx.notify();
            });
        })
        .detach();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.open_route(Route::settings("intelligence"), cx);
    }

    fn open_route(&self, route: Route, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            let _ = workspace.update(cx, |workspace, cx| workspace.open_route(route, true, cx));
        });
    }

    fn busy(&self) -> bool {
        self.phase == Phase::Busy
    }

    fn live_meeting(&self, cx: &gpui::App) -> bool {
        self.context.as_ref().is_some_and(|session| {
            crate::meeting::live::LiveState::mode(cx, session)
                == crate::meeting::live::SessionMode::Active
        })
    }

    fn shown_summary(&self, cx: &gpui::App) -> Option<Arc<str>> {
        if !self.summary_shown(cx) {
            return None;
        }
        match &self.note {
            Some(note) => note.read_with(cx, |note, _| note.shown_summary()).ok(),
            None => self
                .workspace
                .read_with(cx, |workspace, cx| workspace.shown_summary(cx))
                .ok(),
        }
        .flatten()
    }

    fn summary_shown(&self, cx: &gpui::App) -> bool {
        self.context.is_some()
            && matches!(self.route, Route::Session(_))
            && match &self.note {
                Some(note) => note.read_with(cx, |note, _| note.editable_summary_shown()),
                None => self
                    .workspace
                    .read_with(cx, |workspace, cx| workspace.editable_summary_shown(cx)),
            }
            .unwrap_or(false)
    }

    fn submit_draft(&mut self, cx: &mut Context<Self>) {
        self.submit_draft_as(None, cx);
    }

    fn submit_summary_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(summary) = self.summary_edit_target(cx) {
            self.submit_draft_as(Some(summary), cx);
        }
    }

    fn submit_draft_as(&mut self, summary: Option<Arc<str>>, cx: &mut Context<Self>) {
        let composer = self.composer.read(cx);
        let text = composer.text().trim().to_owned();
        if text.is_empty() || self.model_ready(cx) != Some(true) {
            return;
        }
        let doc = composer.doc();
        let refs = self.pending_refs(cx);
        self.sent.push(doc);
        self.composer.update(cx, |composer, cx| composer.clear(cx));
        self.submit(text, refs, summary, cx);
    }

    fn submit(
        &mut self,
        text: String,
        refs: Vec<ContextRef>,
        summary: Option<Arc<str>>,
        cx: &mut Context<Self>,
    ) {
        if self.busy() || self.loading {
            self.next_queued += 1;
            self.queue.push(Queued {
                id: self.next_queued,
                text,
                refs,
                summary,
            });
            cx.notify();
            return;
        }
        self.send(text, refs, summary, cx);
    }

    fn send(
        &mut self,
        text: String,
        refs: Vec<ContextRef>,
        summary: Option<Arc<str>>,
        cx: &mut Context<Self>,
    ) {
        if text.len() > MAX_TEXT {
            self.phase = Phase::Failed("Message exceeds the size limit.".into());
            cx.notify();
            return;
        }
        let user = ChatMessage {
            id: uuid::Uuid::new_v4().to_string(),
            user: true,
            parts: vec![Display::Text(text)],
            created_at: Some(Utc::now()),
            refs,
        };
        if let Some(summary) = summary {
            self.edit_requests.insert(user.id.clone(), summary);
        }
        self.entries.push(Entry::new(user.clone()));
        crate::telemetry::track("message_sent", &[]);
        self.start(user, None, cx);
    }

    fn regenerate(&mut self, cx: &mut Context<Self>) {
        if self.busy() || self.loading {
            return;
        }
        let Some(user) = self.entries.iter().rev().find(|entry| entry.message.user) else {
            return;
        };
        let user = user.message.clone();
        self.edit_requests.remove(&user.id);
        let previous = self
            .entries
            .last()
            .filter(|entry| !entry.message.user)
            .map(|entry| (entry.message.id.clone(), entry.persisted));
        if previous.is_some() {
            self.entries.pop();
        }
        let previous = previous.and_then(|(id, persisted)| persisted.then_some(id));
        self.start(user, previous, cx);
    }

    fn chat_refs(&self) -> Vec<ContextRef> {
        let mut refs: Vec<ContextRef> = Vec::new();
        for reference in self
            .entries
            .iter()
            .filter(|entry| entry.message.user)
            .flat_map(|entry| &entry.message.refs)
        {
            if !refs.contains(reference) {
                refs.push(reference.clone());
            }
        }
        refs
    }

    fn start(&mut self, user: ChatMessage, previous: Option<String>, cx: &mut Context<Self>) {
        let Some(services) = cx.try_global::<AiViewServices>().cloned() else {
            self.phase = Phase::Failed("Intelligence is still starting. Try again shortly.".into());
            cx.notify();
            return;
        };
        let (group, created) = match self.group.clone() {
            Some(group) => (group, false),
            None => (Arc::from(self.draft_key.as_str()), true),
        };
        let session = match services.ai.chat(SessionId(group.clone()), group.clone()) {
            Ok(session) => session,
            Err(error) => {
                self.phase = Phase::Failed(error.to_string());
                cx.notify();
                return;
            }
        };
        self.group = Some(group.clone());
        self.session = Some(session.clone());
        self.run += 1;
        self.phase = Phase::Busy;
        self.clear_stream();
        self.pending = Arc::default();
        self.pending_tools = Arc::default();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let run = self.run;
        let request = user.to_request();
        let history = self
            .entries
            .iter()
            .filter(|entry| entry.message.id != user.id)
            .map(|entry| entry.message.to_request())
            .collect::<Vec<_>>();
        let title = state::fallback_title_for_locale(
            &message_text(&request),
            crate::i18n::current_locale(cx),
        );
        let runtime = self.runtime.clone();
        let context = self.context.clone();
        let refs = self.chat_refs();
        let observer = self.observer();
        let mut tool_context = self.tool_context(&user, cx);
        self.scroll.scroll_to_bottom();
        self.poll(run, cx);
        cx.spawn(async move |this, cx| {
            let mut saved = !created;
            let result = async {
                if created {
                    let _write_guard = services.ai.try_enter_chat_write()?;
                    store::create_group(&runtime, group.clone(), title)?
                        .receive()
                        .await?;
                    saved = true;
                }
                let prompt = services.ai.enqueue(system_prompt(
                    services.clone(),
                    runtime.clone(),
                    context,
                    refs,
                ))?;
                let (system, shown) = cancel
                    .run_until_cancelled(prompt)
                    .await
                    .ok_or(ServiceError::Cancelled)?
                    .map_err(failure)??;
                tool_context.edit_base = shown
                    .filter(|summary| tool_context.edit_request.as_deref() == Some(&*summary.id.0));
                let mut messages = vec![system];
                messages.extend(history);
                if cancel.is_cancelled() {
                    return Err(ServiceError::Cancelled);
                }
                let sent =
                    session.queue_send_with(request, messages, previous, observer, tool_context)?;
                sent.await.map_err(failure)?
            }
            .await;
            let _ = this.update(cx, |this, cx| this.finish(run, group, saved, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn tool_context(&self, user: &ChatMessage, cx: &gpui::App) -> ToolContext {
        let summary = self
            .context
            .as_ref()
            .filter(|session| self.route == Route::Session((*session).clone()))
            .and_then(|_| match &self.note {
                Some(note) => note.read_with(cx, |note, _| note.shown_summary()).ok(),
                None => self
                    .workspace
                    .read_with(cx, |workspace, cx| workspace.shown_summary(cx))
                    .ok(),
            })
            .flatten();
        let reviews = self.reviews.clone();
        ToolContext {
            call_id: String::new(),
            session: self.context.as_ref().map(|session| session.0.to_string()),
            summary: summary.map(|summary| summary.to_string()),
            folders: user
                .refs
                .iter()
                .filter(|reference| reference.kind == MentionKind::Folder)
                .map(|reference| reference.id.clone())
                .collect(),
            pro: crate::product::account::is_pro(cx),
            review: Some(Arc::new(move |id| reviews.unbounded_send(id).is_ok())),
            edit_request: self
                .edit_requests
                .get(&user.id)
                .map(|summary| summary.to_string()),
            edit_base: None,
            user_metadata_json: Some(store::user_metadata_json(&user.refs)),
        }
    }

    fn finish(
        &mut self,
        run: u64,
        group: Arc<str>,
        saved: bool,
        result: Result<Message>,
        cx: &mut Context<Self>,
    ) {
        if run != self.run {
            if result.is_ok() && self.group.as_ref() == Some(&group) {
                if self.busy() {
                    self.stale = true;
                } else {
                    self.load_history(group, cx);
                }
            }
            return;
        }
        if !saved {
            self.group = None;
        }
        self._poll = None;
        self.session = None;
        self.drain_pending();
        self.drain_tools(cx);
        match result {
            Ok(reply) => {
                self.phase = Phase::Ready;
                self.entries
                    .push(Entry::new(ChatMessage::from_reply(&reply)));
            }
            Err(ServiceError::Cancelled) => {
                self.phase = Phase::Ready;
                let mut parts = Vec::new();
                if !self.stream_reasoning.trim().is_empty() {
                    parts.push(Display::Reasoning(self.stream_reasoning.clone()));
                }
                parts.extend(
                    self.stream_tools
                        .iter()
                        .filter(|tool| !tool.running())
                        .cloned()
                        .map(Display::Tool),
                );
                if !self.stream_text.trim().is_empty() {
                    parts.push(Display::Text(self.stream_text.clone()));
                }
                if !parts.is_empty() {
                    let mut entry = Entry::new(ChatMessage {
                        id: uuid::Uuid::new_v4().to_string(),
                        user: false,
                        parts,
                        created_at: None,
                        refs: Vec::new(),
                    });
                    entry.persisted = false;
                    self.entries.push(entry);
                }
            }
            Err(error) => {
                let [failure_stage, error_code, retryable, attempt] =
                    crate::telemetry::failure_properties(&error, "response_stream");
                crate::telemetry::track(
                    "chat_response_failed",
                    &[failure_stage, error_code, retryable, attempt],
                );
                crate::telemetry::capture_operational_error(
                    "chat_response",
                    Some("response_stream"),
                    &error.to_string(),
                    None,
                    None,
                );
                self.phase = Phase::Failed(error.to_string());
            }
        }
        self.clear_stream();
        if std::mem::take(&mut self.stale) {
            self.load_history(group, cx);
        }
        self.send_queued(cx);
        cx.notify();
    }

    fn send_queued(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Ready && !self.loading && !self.queue.is_empty() {
            let next = self.queue.remove(0);
            self.send(next.text, next.refs, next.summary, cx);
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        if let Some(session) = &self.session {
            let _ = session.cancel();
        }
        cx.notify();
    }

    fn detach_run(&mut self) {
        self.run += 1;
        self.stale = false;
        self._poll = None;
        self.session = None;
        self.queue.clear();
        self.phase = Phase::Ready;
        self.markdown.close();
        self.clear_stream();
    }

    fn clear_stream(&mut self) {
        *self
            .pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Default::default();
        self.pending_tools
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        self.stream_text.clear();
        self.stream_reasoning.clear();
        self.stream_blocks.clear();
        self.stream_tools.clear();
    }

    fn drain_pending(&mut self) {
        let (text, reasoning) = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        self.stream_text.push_str(&text);
        self.stream_reasoning.push_str(&reasoning);
    }

    fn observer(&self) -> StreamObserver {
        let (pending, tools) = (self.pending.clone(), self.pending_tools.clone());
        Arc::new(move |update| {
            let mut pending = pending.lock().unwrap_or_else(|poison| poison.into_inner());
            pending.0.push_str(&update.text);
            pending.1.push_str(&update.reasoning);
            if !update.tools.is_empty() {
                tools
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .extend(update.tools);
            }
        })
    }

    fn drain_tools(&mut self, cx: &mut gpui::App) -> bool {
        let updates = std::mem::take(
            &mut *self
                .pending_tools
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        let changed = !updates.is_empty();
        for part in updates.iter().filter_map(ToolPart::from_part) {
            if part.failed() && part.error.as_deref() == Some(crate::meeting::tools::PRO_REQUIRED) {
                crate::product::account::notify_plan_required(cx);
            }
            match self.stream_tools.iter_mut().find(|tool| tool.id == part.id) {
                Some(tool) => *tool = part,
                None => self.stream_tools.push(part),
            }
        }
        changed
    }

    fn poll(&mut self, run: u64, cx: &mut Context<Self>) {
        self._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let updated = this.update(cx, |this, cx| {
                    if this.run != run {
                        return false;
                    }
                    let (text, reasoning) = std::mem::take(
                        &mut *this
                            .pending
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner()),
                    );
                    let tools = this.drain_tools(cx);
                    if !text.is_empty() || !reasoning.is_empty() || tools {
                        this.stream_text.push_str(&text);
                        this.stream_reasoning.push_str(&reasoning);
                        if !text.is_empty() {
                            this.stream_blocks = markdown::parse(&this.stream_text);
                        }
                        cx.notify();
                    }
                    true
                });
                if !matches!(updated, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn remove_queued(&mut self, id: u64, cx: &mut Context<Self>) {
        self.queue.retain(|queued| queued.id != id);
        cx.notify();
    }

    fn copy(&mut self, id: String, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = Some(id.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied.as_deref() == Some(id.as_str()) {
                    this.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    #[doc(hidden)]
    pub fn preview_reply(
        &mut self,
        reasoning: &str,
        text: &str,
        outcome: Option<std::result::Result<(), String>>,
        cx: &mut Context<Self>,
    ) {
        self.run += 1;
        self.phase = Phase::Busy;
        self.stream_reasoning = reasoning.into();
        self.stream_text = text.into();
        self.stream_blocks = markdown::parse(text);
        self.scroll.scroll_to_bottom();
        let group = self.group.clone().unwrap_or_else(|| "".into());
        match outcome {
            Some(Ok(())) => self.finish(self.run, group, true, Err(ServiceError::Cancelled), cx),
            Some(Err(error)) => self.finish(self.run, group, true, Err(failure(error)), cx),
            None => {}
        }
        cx.notify();
    }

    fn show_toast(
        &mut self,
        tone: voice::Tone,
        message: impl Into<crate::application::toasts::Localized>,
        cx: &mut Context<Self>,
    ) {
        use crate::application::toasts::{self, Toast};
        let (message, locale) = message.into().parts();
        let toast = match tone {
            voice::Tone::Warning => Toast::warning(message.clone()),
            voice::Tone::Error => Toast::error(message.clone()),
        };
        let toast = toast.id(message).locale(locale);
        match &self.toasts {
            Some(stack) => toasts::show_in(stack, toast, cx),
            None => toasts::show(toast, cx),
        }
    }

    fn start_voice(&mut self, cx: &mut Context<Self>) {
        self.voice_event(voice::VoiceEvent::Start, cx);
    }

    fn stop_voice(&mut self, cx: &mut Context<Self>) {
        self.voice_event(voice::VoiceEvent::Stop, cx);
    }

    fn voice_event(&mut self, event: voice::VoiceEvent, cx: &mut Context<Self>) {
        use voice::{VoiceEvent::*, VoicePhase::*};
        self.voice = match (std::mem::take(&mut self.voice), event) {
            (Idle, Start) => {
                let recording = crate::meeting::live::LiveState::global(cx)
                    .and_then(|state| state.read(cx).current().map(|live| live.live()))
                    .unwrap_or(false);
                if recording {
                    self.show_toast(
                        voice::Tone::Warning,
                        crate::i18n::t_resolved(
                            "Voice input is unavailable while Anarlog is recording a meeting.",
                            cx,
                        ),
                        cx,
                    );
                    return;
                }
                let Some(backend) = cx.try_global::<voice::Voice>().cloned() else {
                    self.show_toast(
                        voice::Tone::Error,
                        crate::i18n::t_resolved("Could not start voice input", cx),
                        cx,
                    );
                    return;
                };
                let (recording, started) = backend.0.start();
                Starting(
                    recording,
                    cx.spawn(async move |this, cx| {
                        let result = started.await;
                        let _ = this.update(cx, |this, cx| this.voice_event(Started(result), cx));
                    }),
                )
            }
            (Starting(recording, _), Started(Ok(()))) => {
                let started = std::time::Instant::now();
                let tick = cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        let ticked = this.update(cx, |this, cx| {
                            if let Recording(_, started, _) = &this.voice
                                && started.elapsed() >= voice::MAX_RECORDING
                            {
                                this.stop_voice(cx);
                            }
                            cx.notify();
                        });
                        if ticked.is_err() {
                            break;
                        }
                    }
                });
                Recording(recording, started, tick)
            }
            (Starting(..), Started(Err(_))) => {
                self.show_toast(
                    voice::Tone::Error,
                    crate::i18n::t_resolved("Could not start voice input", cx),
                    cx,
                );
                Idle
            }
            (Recording(recording, ..), Stop) => {
                let stop_started = std::time::Instant::now();
                let stopped = recording.stop();
                Transcribing(cx.spawn(async move |this, cx| {
                    let result = stopped.await;
                    let stop_to_text_ms = stop_started.elapsed().as_millis() as u64;
                    let _ = this.update(cx, |this, cx| {
                        this.voice_event(Transcribed(result, stop_to_text_ms), cx)
                    });
                }))
            }
            (Transcribing(_), Transcribed(result, stop_to_text_ms)) => {
                match result {
                    Ok(text) if !text.trim().is_empty() => {
                        let insert_start = std::time::Instant::now();
                        self.composer
                            .update(cx, |composer, cx| composer.insert_text(&text, cx));
                        let insert_ms = insert_start.elapsed().as_millis() as u64;
                        crate::telemetry::track(
                            "dictation_completed",
                            &[
                                ("surface", serde_json::json!("chat")),
                                ("source", serde_json::json!("batch")),
                                ("refined", serde_json::json!(false)),
                                ("delivery", serde_json::json!("insert")),
                                ("stop_to_text_ms", serde_json::json!(stop_to_text_ms)),
                                ("transcript_ms", serde_json::json!(stop_to_text_ms)),
                                ("refine_ms", serde_json::json!(0)),
                                ("insert_ms", serde_json::json!(insert_ms)),
                            ],
                        );
                    }
                    Ok(_) => self.show_toast(
                        voice::Tone::Warning,
                        crate::i18n::t_resolved("No speech detected", cx),
                        cx,
                    ),
                    Err(_) => self.show_toast(
                        voice::Tone::Error,
                        crate::i18n::t_resolved("Could not transcribe voice input", cx),
                        cx,
                    ),
                }
                self.focus_composer = true;
                Idle
            }
            (Discarding(_), Transcribed(..)) | (Starting(..) | Recording(..), Cancel) => Idle,
            (Transcribing(task) | Discarding(task), Cancel) => Discarding(task),
            (phase, _) => phase,
        };
        cx.notify();
    }

    pub(crate) fn mark_copied(&mut self, id: String, cx: &mut Context<Self>) {
        self.markdown.menu = None;
        self.markdown.copied = Some(id.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if this.markdown.copied.as_deref() == Some(id.as_str()) {
                    this.markdown.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn recall(&mut self, previous: bool, cx: &mut Context<Self>) {
        let current = self.composer.read(cx).doc();
        let Some(doc) = self.sent.navigate(previous, &current) else {
            return;
        };
        if doc != current {
            self.composer
                .update(cx, |composer, cx| composer.set_doc(&doc, previous, cx));
        }
        cx.notify();
    }

    fn draft_empty(&self, cx: &gpui::App) -> bool {
        !self.composer.read(cx).has_text()
    }
}

impl Drop for ChatView {
    fn drop(&mut self) {
        self.load.cancel();
    }
}

fn message_text(message: &Message) -> String {
    message
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn system_prompt(
    services: AiViewServices,
    runtime: RuntimeHandle,
    current: Option<SessionId>,
    refs: Vec<ContextRef>,
) -> futures::future::BoxFuture<'static, Result<(Message, Option<DocumentSnapshot>)>> {
    Box::pin(async move {
        let settings = crate::meeting::config::preferences(&services.ai.runtime).await?;
        let language = Some(settings.text("ai_language")).filter(|language| !language.is_empty());
        let system = anlg_template_app::render(anlg_template_app::Template::ChatSystem(
            anlg_template_app::ChatSystem { language },
        ))
        .map_err(failure)?;
        let mut sessions = refs
            .iter()
            .filter(|reference| reference.kind == MentionKind::Session)
            .map(|reference| SessionId(reference.id.as_str().into()))
            .filter(|session| Some(session) != current.as_ref())
            .collect::<Vec<_>>();
        sessions.extend(current.clone());
        let mut blocks = vec![system.clone()];
        let mut shown = None;
        for session in sessions {
            let is_current = current.as_ref() == Some(&session);
            let Ok(context) = (services.context)(session, ContextPurpose::Preview).await else {
                continue;
            };
            if is_current {
                shown = context.summary.as_ref().map(|(summary, _)| summary.clone());
            }
            if let Some(Part::Text { text }) = context
                .history
                .into_iter()
                .find(|message| message.role == Role::System)
                .and_then(|message| message.parts.into_iter().next())
            {
                let block = text.strip_prefix(&system).unwrap_or(&text).trim();
                if !block.is_empty() {
                    blocks.push(block.to_owned());
                }
            }
        }
        for reference in refs
            .into_iter()
            .filter(|reference| reference.kind != MentionKind::Session)
        {
            if let Ok(Some(text)) = store::mention_context(&runtime, reference)?.receive().await {
                blocks.push(text);
            }
        }
        let text = blocks.join("\n\n");
        if text.len() > MAX_TEXT {
            return Err(failure("Meeting context exceeds the provider input limit."));
        }
        Ok((
            Message {
                id: "system".into(),
                role: Role::System,
                parts: vec![Part::Text { text }],
            },
            shown,
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use desktop_runtime::Profile;
    use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
    use gpui::{AppContext, TestAppContext, WeakEntity};

    use super::*;
    use crate::meeting::ai::{AiServices, ProviderAdapter, ProviderEvent, Request};

    fn start_runtime() -> (tempfile::TempDir, RuntimeHandle) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        (directory, runtime)
    }

    #[derive(Clone, Default)]
    struct Model(Arc<ModelState>);

    #[derive(Default)]
    struct ModelState {
        failed: AtomicBool,
        streaming: Mutex<Vec<String>>,
        released: Mutex<Vec<String>>,
        edits: std::sync::atomic::AtomicUsize,
        before_edit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Model {
        fn streaming(&self, text: &str) -> bool {
            self.0
                .streaming
                .lock()
                .unwrap()
                .iter()
                .any(|item| item == text)
        }

        fn release(&self, text: &str) {
            self.0.released.lock().unwrap().push(text.into());
        }
    }

    impl ProviderAdapter for Model {
        fn stream(
            &self,
            request: Request,
        ) -> BoxFuture<'static, Result<BoxStream<'static, Result<ProviderEvent>>>> {
            let state = self.0.clone();
            let text = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .map(message_text)
                .unwrap_or_default();
            let last_user = request
                .messages
                .iter()
                .rposition(|message| message.role == Role::User)
                .unwrap_or_default();
            let decided = request.messages[last_user..]
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| matches!(part, crate::meeting::ai::Part::Tool { .. }));
            Box::pin(async move {
                if text.starts_with("edit:") && !decided {
                    let before = state.before_edit.lock().unwrap().take();
                    if let Some(before) = before {
                        before();
                    }
                    let call = state.edits.fetch_add(1, Ordering::SeqCst) + 1;
                    return Ok(futures::stream::iter([Ok(ProviderEvent::Tool {
                        call_id: format!("call-edit-{call}"),
                        name: "edit_summary".into(),
                        input: serde_json::json!({"content": "Ship the simplified onboarding next release."}),
                    })])
                    .boxed());
                }
                if text == "fail" && !state.failed.swap(true, Ordering::SeqCst) {
                    return Err(failure("The model is unavailable."));
                }
                let first = futures::stream::iter([Ok(ProviderEvent::Text(format!("re: {text}")))]);
                if !text.starts_with("slow") {
                    return Ok(first.boxed());
                }
                state.streaming.lock().unwrap().push(text.clone());
                let rest = futures::stream::once(async move {
                    while !state.released.lock().unwrap().contains(&text) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(ProviderEvent::Text(" more".into()))
                });
                Ok(first.chain(rest).boxed())
            })
        }
    }

    fn chat_with_model(
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, RuntimeHandle, Model, Entity<ChatView>) {
        cx.executor().allow_parking();
        let (directory, runtime) = start_runtime();
        let model = Model::default();
        let provider = model.clone();
        let approvals = crate::meeting::tools::Approvals::default();
        let services = AiViewServices {
            ai: Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new(move |_| {
                        let provider = provider.clone();
                        Box::pin(async move { Ok(Arc::new(provider) as Arc<dyn ProviderAdapter>) })
                    }),
                    crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None),
                    Arc::new(|_| false),
                )
                .unwrap(),
            ),
            context: crate::meeting::context::resolver(runtime.clone()),
            approvals,
        };
        cx.update(|cx| cx.set_global(services));
        let chat = cx.new(|cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        (directory, runtime, model, chat)
    }

    fn wait(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
        for _ in 0..1000 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn idle(cx: &mut TestAppContext, chat: &Entity<ChatView>) {
        wait(cx, |cx| {
            chat.read_with(cx, |chat, _| !chat.busy() && !chat.loading)
        });
    }

    fn texts(cx: &mut TestAppContext, chat: &Entity<ChatView>) -> Vec<String> {
        chat.read_with(cx, |chat, _| {
            chat.entries
                .iter()
                .map(|entry| entry.message.text())
                .collect()
        })
    }

    fn send(cx: &mut TestAppContext, chat: &Entity<ChatView>, text: &str) {
        chat.update(cx, |chat, cx| {
            chat.submit(text.into(), Vec::new(), None, cx)
        });
    }

    #[gpui::test]
    fn a_background_reply_never_streams_into_the_next_chat(cx: &mut TestAppContext) {
        let (_directory, runtime, model, chat) = chat_with_model(cx);
        send(cx, &chat, "slow a");
        wait(cx, |_| model.streaming("slow a"));
        chat.update(cx, |chat, cx| chat.new_chat(cx));
        send(cx, &chat, "slow b");
        model.release("slow a");
        wait(cx, |_| model.streaming("slow b"));
        chat.update(cx, |chat, cx| chat.stop(cx));
        idle(cx, &chat);
        let shown = texts(cx, &chat);
        assert!(!shown.iter().any(|text| text.contains("more")), "{shown:?}");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn retrying_a_failed_first_reply_reuses_its_saved_chat(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        send(cx, &chat, "fail");
        idle(cx, &chat);
        chat.update(cx, |chat, cx| {
            assert!(matches!(chat.phase, Phase::Failed(_)));
            chat.phase = Phase::Ready;
            chat.regenerate(cx);
        });
        idle(cx, &chat);
        chat.read_with(cx, |chat, _| assert_eq!(chat.phase, Phase::Ready));
        assert_eq!(texts(cx, &chat), ["fail", "re: fail"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_new_chats_follow_up_draft_returns_with_it_from_history(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        send(cx, &chat, "hello");
        idle(cx, &chat);
        let group = chat.read_with(cx, |chat, _| chat.group.clone().unwrap());
        let composer = chat.read_with(cx, |chat, _| chat.composer.clone());
        composer.update(cx, |composer, cx| composer.insert_text("and then?", cx));
        chat.update(cx, |chat, cx| chat.select_group("other".into(), cx));
        chat.update(cx, |chat, cx| chat.select_group(group, cx));
        composer.read_with(cx, |composer, _| assert_eq!(composer.text(), "and then?"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stopping_while_a_reply_prepares_never_sends_it(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        chat.update(cx, |chat, cx| {
            chat.submit("hello".into(), Vec::new(), None, cx);
            chat.stop(cx);
        });
        idle(cx, &chat);
        assert_eq!(texts(cx, &chat), ["hello"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_message_sent_while_history_loads_follows_the_history(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        send(cx, &chat, "first");
        idle(cx, &chat);
        let group = chat.read_with(cx, |chat, _| chat.group.clone().unwrap());
        chat.update(cx, |chat, cx| {
            chat.new_chat(cx);
            chat.select_group(group, cx);
            chat.submit("second".into(), Vec::new(), None, cx);
        });
        idle(cx, &chat);
        assert_eq!(
            texts(cx, &chat),
            ["first", "re: first", "second", "re: second"]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn returning_to_a_chat_shows_its_background_reply_once_done(cx: &mut TestAppContext) {
        let (_directory, runtime, model, chat) = chat_with_model(cx);
        send(cx, &chat, "slow a");
        wait(cx, |_| model.streaming("slow a"));
        let group = chat.read_with(cx, |chat, _| chat.group.clone().unwrap());
        chat.update(cx, |chat, cx| {
            chat.new_chat(cx);
            chat.select_group(group, cx);
        });
        idle(cx, &chat);
        model.release("slow a");
        wait(cx, |cx| texts(cx, &chat).len() == 2);
        assert_eq!(texts(cx, &chat), ["slow a", "re: slow a more"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[derive(Clone, Default)]
    struct Voice(Arc<Mutex<Option<futures::channel::oneshot::Sender<Result<String>>>>>);

    impl voice::VoiceInput for Voice {
        fn start(
            &self,
        ) -> (
            Box<dyn voice::VoiceRecording>,
            BoxFuture<'static, Result<()>>,
        ) {
            (Box::new(self.clone()), Box::pin(async { Ok(()) }))
        }
    }

    impl voice::VoiceRecording for Voice {
        fn stop(self: Box<Self>) -> BoxFuture<'static, Result<String>> {
            let (sender, transcript) = futures::channel::oneshot::channel();
            *self.0.lock().unwrap() = Some(sender);
            Box::pin(async move { transcript.await.unwrap_or(Err(ServiceError::Cancelled)) })
        }
    }

    #[gpui::test]
    fn dictation_finishing_after_a_chat_switch_stays_out_of_the_new_draft(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (_directory, runtime) = start_runtime();
        let input = Voice::default();
        cx.update(|cx| cx.set_global(voice::Voice(Arc::new(input.clone()))));
        let chat = cx.new(|cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        cx.run_until_parked();
        chat.update(cx, |chat, cx| {
            chat.stop_voice(cx);
            chat.new_chat(cx);
        });
        cx.run_until_parked();
        let transcript = input.0.lock().unwrap().take().unwrap();
        let _ = transcript.send(Ok("hello there".into()));
        cx.run_until_parked();
        chat.read_with(cx, |chat, cx| {
            assert!(!chat.composer.read(cx).has_content())
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_attachment_only_draft_survives_a_chat_switch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (_directory, runtime) = start_runtime();
        let chat = cx.new(|cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        let draft = serde_json::json!({"type": "doc", "content": [{"type": "paragraph", "content": [
            {"type": "attachment", "attrs": {"id": "a1", "name": "notes.txt", "mimeType": "text/plain", "url": null, "size": 6}}
        ]}]});
        chat.update(cx, |chat, cx| {
            chat.select_group("one".into(), cx);
            chat.composer
                .update(cx, |composer, cx| composer.set_doc(&draft, false, cx));
            chat.select_group("two".into(), cx);
            chat.select_group("one".into(), cx);
            assert!(chat.composer.read(cx).has_content());
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_windows_chat_edits_the_summary_that_window_shows(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (_directory, runtime) = start_runtime();
        let open = futures::executor::block_on(
            runtime
                .create_note("Design critique".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let id = session.clone();
        let insert = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                         VALUES ('critique-summary', ?, 'summary', '', 'prosemirror_json', '{\"type\":\"doc\"}', 0)"
                            .into(),
                        vec![serde_json::json!(id)],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap();
        futures::executor::block_on(insert.receive()).unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) = cx.add_window_view(|window, cx| {
            crate::workspace::NoteView::new(runtime.clone(), window, cx)
        });
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if note.read_with(cx, |note, _| note.shown_summary().is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let chat = cx.new(|cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        let summary = chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session), cx);
            let user = ChatMessage {
                id: "u".into(),
                user: true,
                parts: Vec::new(),
                created_at: None,
                refs: Vec::new(),
            };
            chat.tool_context(&user, cx).summary
        });
        assert_eq!(summary.as_deref(), Some("critique-summary"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn workspace_window(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        RuntimeHandle,
        Entity<WorkspaceView>,
        &mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let lane = crate::contracts::LaneContext {
            runtime: runtime.clone(),
        };
        let (workspace, cx) =
            cx.add_window_view(|window, cx| WorkspaceView::new(lane, ready, window, cx));
        (directory, runtime, workspace, cx)
    }

    #[gpui::test]
    fn opening_ai_settings_from_chat_navigates_after_the_click(cx: &mut TestAppContext) {
        let (_directory, runtime, workspace, cx) = workspace_window(cx);
        cx.run_until_parked();
        let chat = workspace.read_with(cx, |workspace, _| workspace.chat().clone());
        chat.update(cx, |chat, cx| chat.open_settings(cx));
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.current_route()),
            Route::settings("intelligence")
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_review_request_opens_a_stored_pending_edit_but_not_one_cancelled_before_the_chat_saw_it(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, workspace, cx) = workspace_window(cx);
        let mut created = None;
        crate::test_support::wait_until(cx.executor(), "the note to be created", || match runtime
            .create_note("Design critique".into())
        {
            Err(ServiceError::Busy) => false,
            result => {
                created = Some(result.unwrap());
                true
            }
        });
        let open = futures::executor::block_on(created.unwrap().receive()).unwrap();
        let session = open.summary.id.clone();
        futures::executor::block_on(crate::workspace::proposals::persist_chat(
            &runtime,
            crate::workspace::proposals::NewProposal {
                id: "call-manual".into(),
                session_id: session.0.clone(),
                kind: crate::workspace::proposals::MEMO,
                target_id: session.0.clone(),
                current: String::new(),
                proposed: "Agenda".into(),
            },
        ))
        .unwrap();
        let chat = workspace.read_with(cx, |workspace, _| workspace.chat().clone());
        let route = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _| workspace.current_route())
        };
        for id in ["call-cancelled", "call-manual"] {
            chat.read_with(cx, |chat, _| chat.reviews.unbounded_send(id.into()))
                .unwrap();
        }
        crate::test_support::wait_until(cx.executor(), "the manual review to open", || {
            route(cx) == Route::Edit("call-manual".into())
        });
        assert!(
            !workspace
                .read_with(cx, |workspace, _| workspace.visited_routes())
                .contains(&Route::Edit("call-cancelled".into()))
        );
        assert!(
            futures::executor::block_on(crate::workspace::proposals::load(
                &runtime,
                "call-cancelled".into()
            ))
            .unwrap()
            .is_none()
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_dropped_on_chat_rides_with_the_next_message_only(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let chat = cx.new(|cx| ChatView::new(runtime, WeakEntity::new_invalid(), cx));
        let session = |id: &str| ContextRef {
            kind: MentionKind::Session,
            id: id.into(),
        };
        chat.update(cx, |chat, cx| {
            chat.add_dropped_session(SessionId("a".into()), cx);
            chat.add_dropped_session(SessionId("a".into()), cx);
            assert_eq!(chat.pending_refs(cx), [session("a")]);
            assert!(chat.pending_refs(cx).is_empty());
            chat.add_dropped_session(SessionId("b".into()), cx);
            chat.new_chat(cx);
            assert!(chat.pending_refs(cx).is_empty());
        });
    }

    #[gpui::test]
    fn chat_bottom_anchor_follows_stream_until_user_scrolls_up_then_repins_at_bottom(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, model, _) = chat_with_model(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let runtime_view = runtime.clone();
        let (chat, cx) =
            cx.add_window_view(|_, cx| ChatView::new(runtime_view, WeakEntity::new_invalid(), cx));
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(240.)));
        chat.update(cx, |chat, cx| {
            chat.mode = ChatMode::RightPanelOpen;
            chat.entries = (0..18)
                .map(|index| {
                    Entry::new(ChatMessage {
                        id: format!("m-{index}"),
                        user: index % 2 == 0,
                        parts: vec![Display::Text(format!(
                            "Message {index} line one\nMessage {index} line two\nMessage {index} line three"
                        ))],
                        created_at: None,
                        refs: Vec::new(),
                    })
                })
                .collect();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        send(cx, &chat, "slow stream");
        wait(cx, |_| model.streaming("slow stream"));
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let scroll_center = chat.read_with(cx, |chat, _| {
            assert!(chat.scroll.is_pinned());
            assert!(chat.scroll.is_at_bottom());
            assert!(chat.scroll.handle().max_offset().y > gpui::px(100.));
            chat.scroll.handle().bounds().center()
        });

        cx.simulate_event(gpui::ScrollEvent {
            position: scroll_center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(24.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let offset_while_reading = chat.read_with(cx, |chat, _| {
            assert!(!chat.scroll.is_pinned());
            assert!(!chat.scroll.is_at_bottom());
            chat.scroll.handle().offset().y
        });

        model.release("slow stream");
        idle(cx, &chat);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let remaining_to_bottom = chat.read_with(cx, |chat, _| {
            assert!(!chat.scroll.is_pinned());
            assert_eq!(chat.scroll.handle().offset().y, offset_while_reading);
            chat.scroll.distance_from_bottom()
        });

        cx.simulate_event(gpui::ScrollEvent {
            position: scroll_center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(
                gpui::px(0.),
                -remaining_to_bottom - gpui::px(40.),
            )),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        chat.read_with(cx, |chat, _| {
            assert!(chat.scroll.is_pinned());
            assert!(chat.scroll.is_at_bottom());
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn chat_composer_and_timestamps_track_locale_switches(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (_directory, runtime) = start_runtime();
        let chat = cx.new(|cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        chat.read_with(cx, |chat, cx| {
            assert_eq!(chat.composer.read(cx).placeholder.as_ref(), "Ask anything");
        });
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new("ko")));
        cx.run_until_parked();
        chat.read_with(cx, |chat, cx| {
            assert_eq!(crate::i18n::current_locale(cx), "ko");
            let now = chrono::Utc::now();
            assert!(
                state::local_timestamp_for_locale(now, true, crate::i18n::current_locale(cx))
                    .starts_with("오늘 ")
            );
            assert_eq!(
                chat.composer.read(cx).placeholder.as_ref(),
                crate::i18n::t("Ask anything", cx)
            );
        });
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new("es")));
        cx.run_until_parked();
        chat.read_with(cx, |_, cx| {
            let now = chrono::Utc::now();
            assert!(
                state::local_timestamp_for_locale(now, true, crate::i18n::current_locale(cx))
                    .starts_with("Hoy ")
            );
            assert_eq!(crate::i18n::t("Transcribing…", cx), "Transcribiendo…");
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn user_message_pill_becomes_a_squircle_when_the_same_text_wraps(cx: &mut TestAppContext) {
        use gpui::{px, size};

        let (_directory, runtime) = start_runtime();
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_corner_smoothing(crate::ui::theme::radius::SMOOTHING));
        let (chat, cx) = cx
            .add_window_view(|_, cx| ChatView::new(runtime.clone(), WeakEntity::new_invalid(), cx));
        let mut bubble = |text: &str, width| {
            chat.update(cx, |chat, cx| {
                chat.mode = ChatMode::RightPanelOpen;
                chat.entries = vec![Entry::new(ChatMessage {
                    id: "question".into(),
                    user: true,
                    parts: vec![Display::Text(text.into())],
                    created_at: None,
                    refs: Vec::new(),
                })];
                cx.notify();
            });
            cx.simulate_resize(size(px(width), px(400.)));
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window
                    .painted_quads()
                    .into_iter()
                    .find(|quad| {
                        quad.background == gpui::rgb(0xffedbb).into()
                            && quad.corner_radii.top_left.as_f32() > 0.
                    })
                    .expect("painted user message")
            })
        };
        for text in [
            "Who owns the QA matrix for this release?",
            "#### Who owns the QA matrix?",
        ] {
            let single = bubble(text, 640.);
            let wrapped = bubble(text, 240.);
            assert_eq!(
                single.corner_radii.top_left.as_f32() * 2.,
                single.bounds.size.height.as_f32()
            );
            assert!(wrapped.bounds.size.height > single.bounds.size.height);
            assert!(
                wrapped.corner_radii.top_left.as_f32() * 2. < wrapped.bounds.size.height.as_f32()
            );
            assert!(wrapped.corner_smoothing > 0.);
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn new_chat_clears_previous_replies_from_selection_and_copy(cx: &mut TestAppContext) {
        let (_directory, runtime, _, _) = chat_with_model(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let runtime_view = runtime.clone();
        let (chat, cx) =
            cx.add_window_view(|_, cx| ChatView::new(runtime_view, WeakEntity::new_invalid(), cx));
        cx.simulate_resize(gpui::size(gpui::px(420.), gpui::px(320.)));
        chat.update(cx, |chat, cx| {
            chat.mode = ChatMode::RightPanelOpen;
            chat.entries = vec![Entry::new(ChatMessage {
                id: "m-1".into(),
                user: false,
                parts: vec![Display::Text("Secret reply from earlier chat".into())],
                created_at: None,
                refs: Vec::new(),
            })];
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let old_reply_pt = chat.read_with(cx, |chat, _| {
            chat.markdown
                .selection
                .current_painted()
                .borrow()
                .iter()
                .find(|p| p.text.contains("Secret reply"))
                .expect("previous reply painted")
                .layout
                .bounds()
                .center()
        });

        chat.update(cx, |chat, cx| chat.new_chat(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|_, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".into()))
        });
        cx.simulate_mouse_down(
            old_reply_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            old_reply_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".into())
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn fullscreen_table_opens_links_supports_selection_and_occludes_background_chat(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, _) = chat_with_model(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let runtime_view = runtime.clone();
        let (chat, cx) =
            cx.add_window_view(|_, cx| ChatView::new(runtime_view, WeakEntity::new_invalid(), cx));
        cx.simulate_resize(gpui::size(gpui::px(560.), gpui::px(420.)));
        let md = "| Resource | Notes |\n|---|---|\n| [Table docs](https://table.example) | Modal cell |\n";
        chat.update(cx, |chat, cx| {
            chat.mode = ChatMode::RightPanelOpen;
            chat.entries = vec![
                Entry::new(ChatMessage {
                    id: "m-1".into(),
                    user: false,
                    parts: vec![Display::Text(md.into())],
                    created_at: None,
                    refs: Vec::new(),
                }),
                Entry::new(ChatMessage {
                    id: "m-2".into(),
                    user: false,
                    parts: vec![Display::Text(
                        "Lower paragraph with [background link](https://background.example)."
                            .into(),
                    )],
                    created_at: None,
                    refs: Vec::new(),
                }),
            ];
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let bg_link_pt = chat.read_with(cx, |chat, _| {
            let painted = chat.markdown.selection.current_painted();
            let painted = painted.borrow();
            let lower = painted
                .iter()
                .find(|p| p.text.contains("background link"))
                .expect("background link painted");
            let start = lower.text.find("background link").unwrap();
            let end = start + "background link".len();
            crate::ui::selectable_text::layout_byte_rects(&lower.layout, start..end, false)[0]
                .center()
        });

        let table_blocks = markdown::parse(md);
        let markdown::Block::Table { header, rows } = table_blocks
            .into_iter()
            .find(|block| matches!(block, markdown::Block::Table { .. }))
            .expect("parsed table")
        else {
            unreachable!()
        };
        chat.update(cx, |chat, cx| {
            chat.markdown
                .open_fullscreen(("chat-md-0-fullscreen".into(), header, rows));
            cx.notify();
        });
        cx.update(|window, cx| {
            let focus = chat.read(cx).focus.clone();
            focus.focus(window, cx);
            window.draw(cx).clear(cx);
        });

        let (link_word_pt, link_center) = chat.read_with(cx, |chat, _| {
            let painted = chat.markdown.fullscreen_selection.current_painted();
            let painted = painted.borrow();
            let cell = painted
                .iter()
                .find(|p| p.text.contains("Table docs"))
                .expect("fullscreen table link painted");
            let start = cell.text.find("Table").unwrap();
            let word_pt = crate::ui::selectable_text::layout_byte_rects(
                &cell.layout,
                start..start + "Table".len(),
                false,
            )[0]
            .center();
            let link_pt = crate::ui::selectable_text::layout_byte_rects(
                &cell.layout,
                start..start + "Table docs".len(),
                false,
            )[0]
            .center();
            (word_pt, link_pt)
        });

        cx.simulate_mouse_down(bg_link_pt, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(bg_link_pt, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.executor()
            .advance_clock(crate::ui::selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);

        cx.simulate_event(gpui::MouseDownEvent {
            position: link_word_pt,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: link_word_pt,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 1,
        });
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        cx.simulate_event(gpui::MouseDownEvent {
            position: link_word_pt,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: link_word_pt,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
        });
        cx.executor()
            .advance_clock(crate::ui::selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Table".into())
        );

        cx.simulate_mouse_down(
            link_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            link_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.executor()
            .advance_clock(crate::ui::selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some("https://table.example"));

        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied fullscreen table");
        assert!(copied.contains("Table docs"), "{copied}");
        assert!(copied.contains("Modal cell"), "{copied}");
        assert!(!copied.contains("background link"), "{copied}");

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn scrolled_off_chat_link_behind_toolbar_is_not_clickable(cx: &mut TestAppContext) {
        let (_directory, runtime, _, _) = chat_with_model(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let runtime_view = runtime.clone();
        let (chat, cx) =
            cx.add_window_view(|_, cx| ChatView::new(runtime_view, WeakEntity::new_invalid(), cx));
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(240.)));
        chat.update(cx, |chat, cx| {
            chat.mode = ChatMode::RightPanelOpen;
            let mut entries = vec![Entry::new(ChatMessage {
                id: "m-0".into(),
                user: false,
                parts: vec![Display::Text(
                    "Open [scrolled link](https://scrolled.example) now.".into(),
                )],
                created_at: None,
                refs: Vec::new(),
            })];
            entries.extend((1..16).map(|index| {
                Entry::new(ChatMessage {
                    id: format!("m-{index}"),
                    user: index % 2 == 1,
                    parts: vec![Display::Text(format!(
                        "Filler message {index} line one\nFiller message {index} line two"
                    ))],
                    created_at: None,
                    refs: Vec::new(),
                })
            }));
            chat.entries = entries;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let scroll_center = chat.read_with(cx, |chat, _| chat.scroll.handle().bounds().center());
        cx.simulate_event(gpui::ScrollEvent {
            position: scroll_center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(24.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let shift_into_toolbar = chat.read_with(cx, |chat, _| {
            assert!(!chat.scroll.is_pinned());
            let painted = chat.markdown.selection.current_painted();
            let painted = painted.borrow();
            let first = painted
                .iter()
                .find(|p| p.text.contains("scrolled link"))
                .expect("first message painted");
            let start = first.text.find("scrolled link").unwrap();
            let end = start + "scrolled link".len();
            let link_y =
                crate::ui::selectable_text::layout_byte_rects(&first.layout, start..end, false)[0]
                    .center()
                    .y;
            let scroll_top = chat.scroll.handle().bounds().top();
            assert!(scroll_top > gpui::px(20.), "expected toolbar above scroll");
            let target_y = scroll_top * 0.5;
            chat.scroll.handle().offset().y + (target_y - link_y)
        });
        chat.update(cx, |chat, cx| {
            chat.scroll
                .handle()
                .set_offset(gpui::point(gpui::px(0.), shift_into_toolbar));
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let (hidden_link_pt, scroll_top) = chat.read_with(cx, |chat, _| {
            let painted = chat.markdown.selection.current_painted();
            let painted = painted.borrow();
            let first = painted
                .iter()
                .find(|p| p.text.contains("scrolled link"))
                .expect("scrolled-off message stays in document order");
            let start = first.text.find("scrolled link").unwrap();
            let end = start + "scrolled link".len();
            let pt =
                crate::ui::selectable_text::layout_byte_rects(&first.layout, start..end, false)[0]
                    .center();
            assert!(!first.visible_bounds.contains(&pt));
            (pt, chat.scroll.handle().bounds().top())
        });
        assert!(hidden_link_pt.y > gpui::px(0.) && hidden_link_pt.y < scroll_top);

        cx.simulate_mouse_down(
            hidden_link_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            hidden_link_pt,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.executor()
            .advance_clock(crate::ui::selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn workspace_chat_persists_mentions_before_pause_and_preserves_metadata_on_regenerate(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Mutex, mpsc};

        use futures::StreamExt;
        use serde_json::Value;

        struct PausingWorkspaceChatProvider {
            first_started: Mutex<Option<mpsc::Sender<CancellationToken>>>,
            first_release: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
        }

        impl crate::meeting::ai::ProviderAdapter for PausingWorkspaceChatProvider {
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
                if let Some(tx) = self.first_started.lock().unwrap().take() {
                    let _ = tx.send(request.cancellation);
                    let release = self.first_release.lock().unwrap().take();
                    return Box::pin(async move {
                        let stream = futures::stream::once(async move {
                            if let Some(release) = release {
                                let _ = release.await;
                            }
                            Ok(crate::meeting::ai::ProviderEvent::Text(
                                "Cancelled reply".into(),
                            ))
                        })
                        .boxed();
                        Ok(stream)
                    });
                }
                Box::pin(async move {
                    let stream = futures::stream::once(async move {
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "Regenerated answer".into(),
                        ))
                    })
                    .boxed();
                    Ok(stream)
                })
            }
        }

        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: dir.path().join("chat-metadata-pause.sqlite"),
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

        let (started_tx, started_rx) = mpsc::channel::<CancellationToken>();
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
            Arc::new(PausingWorkspaceChatProvider {
                first_started: Mutex::new(Some(started_tx)),
                first_release: Mutex::new(Some(release_rx)),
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

        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(AiViewServices {
                ai: ai.clone(),
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
        });
        let runtime_view = runtime.clone();
        let (chat, cx) =
            cx.add_window_view(|_, cx| ChatView::new(runtime_view, WeakEntity::new_invalid(), cx));

        let mention = ContextRef {
            kind: MentionKind::Folder,
            id: "folder-q1".into(),
        };
        let prompt = ChatMessage {
            id: "u-meta-1".into(),
            user: true,
            parts: vec![Display::Text("Summarize Q1 goals".into())],
            created_at: None,
            refs: vec![mention],
        };
        chat.update(cx, |chat, cx| {
            chat.entries.push(Entry::new(prompt.clone()));
            chat.start(prompt, None, cx);
        });

        let cancel_token = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                cx.run_until_parked();
                if let Ok(token) = started_rx.try_recv() {
                    break token;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "workspace chat provider should start streaming"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        futures::executor::block_on(ai.pause_chat());
        assert!(cancel_token.is_cancelled());

        let rows = sql(
            "SELECT role, metadata_json FROM chat_messages WHERE id = 'u-meta-1'",
            vec![],
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["role"].as_str(), Some("user"));
        let original_metadata = rows[0]["metadata_json"].as_str().unwrap().to_owned();
        let parsed: Value = serde_json::from_str(&original_metadata).unwrap();
        assert_eq!(parsed["chatScope"].as_str(), Some("general"));
        assert_eq!(
            parsed["contextRefs"][0]["folderId"].as_str(),
            Some("folder-q1"),
            "folder mention metadata must already be persisted when writer pause returns"
        );
        assert!(
            sql(
                "SELECT id FROM chat_messages WHERE role = 'assistant'",
                vec![],
            )
            .is_empty(),
            "paused stream must not persist an assistant row"
        );

        let _ = release_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if !chat.read_with(cx, |chat, _| chat.busy()) {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        ai.resume_chat();
        std::thread::sleep(Duration::from_millis(5));
        chat.update(cx, |chat, cx| chat.regenerate(cx));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let done = !chat.read_with(cx, |chat, _| chat.busy())
                && !sql(
                    "SELECT id FROM chat_messages WHERE role = 'assistant'",
                    vec![],
                )
                .is_empty();
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "regenerated workspace chat should complete after resume"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let after_regen = sql(
            "SELECT metadata_json FROM chat_messages WHERE id = 'u-meta-1'",
            vec![],
        );
        assert_eq!(
            after_regen[0]["metadata_json"].as_str(),
            Some(original_metadata.as_str()),
            "regenerating an existing prompt must preserve its original metadata_json"
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_voice_error_is_a_toast_in_the_chats_window(cx: &mut TestAppContext) {
        use crate::application::toasts::{self, Toasts};
        const ERROR: &str = "Could not start voice input";
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let app = cx.update(toasts::install);
        let shown = |stack: &Entity<Toasts>, cx: &TestAppContext| {
            stack.read_with(cx, |stack, _| stack.showing(ERROR))
        };
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        assert!(shown(&app, cx));

        cx.update(|cx| toasts::dismiss(ERROR, cx));
        let note_window = cx.update(toasts::stack);
        chat.update(cx, |chat, cx| {
            chat.set_toasts(note_window.clone());
            chat.start_voice(cx)
        });
        assert!(shown(&note_window, cx));
        assert!(!shown(&app, cx));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_failed_inline_edit_decision_is_a_toast_in_the_chats_window(cx: &mut TestAppContext) {
        use crate::application::toasts::{self, Toasts};
        const UNAVAILABLE: &str = "Proposal not found";
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let app = cx.update(toasts::install);
        let note_window = cx.update(toasts::stack);
        let shown = |stack: &Entity<Toasts>, cx: &TestAppContext| {
            stack.read_with(cx, |stack, _| stack.showing(UNAVAILABLE))
        };
        chat.update(cx, |chat, cx| {
            chat.set_toasts(note_window.clone());
            chat.review_edit("missing".into(), true, cx);
        });
        wait(cx, |cx| shown(&note_window, cx));
        assert!(shown(&note_window, cx));
        assert!(!shown(&app, cx));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn summary_note(
        cx: &mut TestAppContext,
        runtime: &RuntimeHandle,
    ) -> (SessionId, Entity<crate::workspace::NoteView>) {
        let open = futures::executor::block_on(
            runtime
                .create_note("Design critique".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session = open.summary.id.clone();
        let id = session.clone();
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order) VALUES ('summary-1', ?, 'summary', 'Summary', 'prosemirror_json', ?, 0)".into(),
                            vec![serde_json::json!(id), serde_json::json!(ORIGINAL_SUMMARY)],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let window = cx
            .add_window(|window, cx| crate::workspace::NoteView::new(runtime.clone(), window, cx));
        let note = window.root(cx).unwrap();
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        let key = session.0.clone();
        wait(cx, |cx| {
            note.read_with(cx, |note, cx| note.takes_summary_edit(&key, cx))
        });
        (session, note)
    }

    const ORIGINAL_SUMMARY: &str = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","marks":[{"type":"bold"}],"text":"Ship the simplified onboarding."}]}]}"#;

    fn summary_body(runtime: &RuntimeHandle, session: &SessionId) -> String {
        futures::executor::block_on(
            runtime
                .load_document(
                    desktop_runtime::DocumentId("summary-1".into()),
                    Some(session.clone()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap()
        .body
        .to_string()
    }

    fn edit_summary(
        cx: &mut TestAppContext,
        chat: &Entity<ChatView>,
        runtime: &RuntimeHandle,
        session: &SessionId,
        call: &str,
        request: Option<&str>,
    ) -> std::sync::mpsc::Receiver<Result<Value>> {
        let reviews = chat.read_with(cx, |chat, _| chat.reviews.clone());
        let review = Arc::new(move |id| reviews.unbounded_send(id).is_ok());
        edit_summary_with(cx, runtime, session, call, request, review)
    }

    fn edit_summary_with(
        cx: &mut TestAppContext,
        runtime: &RuntimeHandle,
        session: &SessionId,
        call: &str,
        request: Option<&str>,
        review: crate::meeting::ai::ReviewOpener,
    ) -> std::sync::mpsc::Receiver<Result<Value>> {
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let context = ToolContext {
            call_id: call.into(),
            session: Some(session.0.to_string()),
            summary: Some("summary-1".into()),
            review: Some(review),
            edit_request: request.map(Into::into),
            edit_base: request.map(|_| summary_snapshot(runtime, session)),
            ..Default::default()
        };
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals, None);
        let tool = crate::meeting::ai::MeetingTool::EditSummary {
            session_id: None,
            enhanced_note_id: None,
            content: "Ship the simplified onboarding next release.".into(),
        };
        let (sender, result) = std::sync::mpsc::channel();
        let run = execute(tool, context, CancellationToken::new());
        std::thread::spawn(move || {
            let _ = sender.send(futures::executor::block_on(run));
        });
        result
    }

    #[gpui::test]
    fn a_summary_edit_asked_for_in_the_open_notes_chat_applies_at_once_and_can_be_undone(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let result = edit_summary(
            cx,
            &chat,
            &runtime,
            &session,
            "call-summary",
            Some("summary-1"),
        );
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "applied"})
        );
        assert!(summary_body(&runtime, &session).contains("next release"));
        assert_eq!(receipt(cx, "call-summary"), Some((true, false)));
        assert_eq!(status(&runtime, "call-summary").as_deref(), Some("applied"));

        chat.update(cx, |chat, cx| chat.undo_edit("call-summary".into(), cx));
        wait(cx, |cx| receipt(cx, "call-summary") == Some((true, true)));
        assert_eq!(receipt(cx, "call-summary"), Some((true, true)));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn status(runtime: &RuntimeHandle, id: &str) -> Option<String> {
        futures::executor::block_on(crate::workspace::proposals::load(runtime, id.into()))
            .unwrap()
            .map(|proposal| proposal.status.to_string())
    }

    fn summary_snapshot(runtime: &RuntimeHandle, session: &SessionId) -> DocumentSnapshot {
        futures::executor::block_on(
            runtime
                .load_document(
                    desktop_runtime::DocumentId("summary-1".into()),
                    Some(session.clone()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap()
    }

    fn save_summary(runtime: &RuntimeHandle, session: &SessionId, text: &str) {
        let base = futures::executor::block_on(
            runtime
                .load_document(
                    desktop_runtime::DocumentId("summary-1".into()),
                    Some(session.clone()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        let body = anlg_tiptap::md_to_tiptap_json(text)
            .unwrap()
            .to_string()
            .into();
        futures::executor::block_on(
            runtime
                .save_document(desktop_runtime::SaveDocument { base, body })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_is_not_an_open_proposal_until_it_needs_review(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let (held, opened) = std::sync::mpsc::channel::<Arc<str>>();
        let held = Mutex::new(held);
        let review: crate::meeting::ai::ReviewOpener =
            Arc::new(move |id| held.lock().unwrap().send(id).is_ok());
        let reviews = chat.read_with(cx, |chat, _| chat.reviews.clone());

        let applied = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-direct",
            Some("summary-1"),
            review.clone(),
        );
        wait(cx, |_| approvals.is_pending("call-direct"));
        assert_eq!(status(&runtime, "call-direct"), None);
        futures::executor::block_on(crate::workspace::proposals::decline(
            &runtime,
            "call-direct".into(),
        ))
        .unwrap();
        reviews.unbounded_send(opened.recv().unwrap()).unwrap();
        assert_eq!(
            outcome(cx, &applied),
            serde_json::json!({"status": "applied"})
        );
        assert_eq!(status(&runtime, "call-direct").as_deref(), Some("applied"));
        futures::executor::block_on(crate::workspace::proposals::decline(
            &runtime,
            "call-direct".into(),
        ))
        .unwrap();
        assert_eq!(status(&runtime, "call-direct").as_deref(), Some("applied"));

        let stale = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-stale",
            Some("summary-1"),
            review,
        );
        wait(cx, |_| approvals.is_pending("call-stale"));
        assert_eq!(status(&runtime, "call-stale"), None);
        save_summary(&runtime, &session, "Edited by hand.");
        reviews.unbounded_send(opened.recv().unwrap()).unwrap();
        wait(cx, |_| status(&runtime, "call-stale").is_some());
        wait(cx, |cx| {
            chat.read_with(cx, |chat, _| !chat.deciding.contains_key("call-stale"))
        });
        assert_eq!(status(&runtime, "call-stale").as_deref(), Some("pending"));
        assert!(approvals.is_pending("call-stale"));
        assert_eq!(receipt(cx, "call-stale"), None);
        assert!(summary_body(&runtime, &session).contains("Edited by hand."));

        chat.update(cx, |chat, cx| {
            chat.review_edit("call-stale".into(), false, cx)
        });
        assert_eq!(
            outcome(cx, &stale),
            serde_json::json!({"status": "declined"})
        );
        assert_eq!(status(&runtime, "call-stale").as_deref(), Some("declined"));
        assert!(summary_body(&runtime, &session).contains("Edited by hand."));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_waits_for_review_once_another_tab_is_shown(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        note.update(cx, |note, cx| note.select_memos_tab(cx));
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = waits_for_review(
            cx,
            &chat,
            &runtime,
            &session,
            "call-hidden",
            Some("summary-1"),
        );
        assert!(approvals.resolve("call-hidden", false));
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn declining_a_requested_summary_edit_before_the_chat_takes_it_leaves_the_summary_alone(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-early",
            Some("summary-1"),
            Arc::new(|_| true),
        );
        wait(cx, |_| approvals.is_pending("call-early"));
        chat.update(cx, |chat, cx| {
            chat.review_edit("call-early".into(), false, cx);
            let _ = chat.reviews.unbounded_send("call-early".into());
        });
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        cx.run_until_parked();
        assert_eq!(receipt(cx, "call-early"), None);
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn declining_a_requested_summary_edit_is_reported_while_the_database_queue_is_full(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, _note) = summary_note(cx, &runtime);
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-busy",
            Some("summary-1"),
            Arc::new(|_| true),
        );
        wait(cx, |_| approvals.is_pending("call-busy"));
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let mut queued = vec![
            runtime
                .submit(move |_| async move {
                    let _ = held.await;
                    Ok(())
                })
                .unwrap(),
        ];
        while let Ok(reply) = runtime.submit(|_| async { Ok(()) }) {
            queued.push(reply);
        }
        chat.update(cx, |chat, cx| {
            chat.review_edit("call-busy".into(), false, cx)
        });
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        release.send(()).unwrap();
        for reply in queued {
            futures::executor::block_on(reply.receive()).unwrap();
        }
        assert_eq!(status(&runtime, "call-busy"), None);
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_first_decision_on_a_summary_edit_wins_and_the_second_is_refused(
        cx: &mut TestAppContext,
    ) {
        use crate::{application::toasts, workspace::edit_review};
        const REFUSED: &str = "This edit is no longer pending.";
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, _note) = summary_note(cx, &runtime);
        let toasts = cx.update(toasts::install);
        for (call, approved, decided) in [
            ("call-decline-first", false, "declined"),
            ("call-apply-first", true, "applied"),
        ] {
            let result = waits_for_review(cx, &chat, &runtime, &session, call, None);
            let tab = cx.update(|cx| {
                edit_review::decide(
                    runtime.clone(),
                    WeakEntity::new_invalid(),
                    call.into(),
                    approved,
                    cx,
                )
            });
            chat.update(cx, |chat, cx| chat.review_edit(call.into(), !approved, cx));
            assert_eq!(outcome(cx, &result), serde_json::json!({"status": decided}));
            futures::executor::block_on(tab).unwrap();
            assert_eq!(status(&runtime, call).as_deref(), Some(decided));
            assert_eq!(
                summary_body(&runtime, &session) != ORIGINAL_SUMMARY,
                approved
            );
            assert!(toasts.read_with(cx, |toasts, _| toasts.showing(REFUSED)));
            cx.update(|cx| toasts::dismiss(REFUSED, cx));
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn leaving_the_review_tab_while_an_edit_is_applying_does_not_decline_it(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, _note) = summary_note(cx, &runtime);
        let result = waits_for_review(cx, &chat, &runtime, &session, "call-leave", None);
        let review = cx.new(|cx| {
            crate::workspace::edit_review::EditReview::new(
                "call-leave".into(),
                runtime.clone(),
                WeakEntity::new_invalid(),
                cx,
            )
        });
        review.update(cx, |review, cx| review.review(true, cx));
        drop(review);
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "applied"})
        );
        assert_eq!(status(&runtime, "call-leave").as_deref(), Some("applied"));
        assert!(summary_body(&runtime, &session).contains("next release"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_waits_for_review_when_its_note_is_left_while_checking_sharing(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-left",
            Some("summary-1"),
            Arc::new(|_| true),
        );
        wait(cx, |_| approvals.get("call-left").is_some());
        chat.update(cx, |chat, cx| {
            assert!(chat.edit_proposed("call-left".into(), cx));
            chat.set_route(Route::Home, cx);
        });
        wait(cx, |_| {
            status(&runtime, "call-left").is_some() && !approvals.is_claimed("call-left")
        });
        assert_eq!(status(&runtime, "call-left").as_deref(), Some("pending"));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        assert!(approvals.resolve("call-left", false));
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_no_chat_received_is_stored_for_review(cx: &mut TestAppContext) {
        let (_directory, runtime, _, _chat) = chat_with_model(cx);
        let (session, _note) = summary_note(cx, &runtime);
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = edit_summary_with(
            cx,
            &runtime,
            &session,
            "call-unopened",
            Some("summary-1"),
            Arc::new(|_| false),
        );
        wait(cx, |_| {
            status(&runtime, "call-unopened").is_some() && approvals.is_pending("call-unopened")
        });
        assert_eq!(
            status(&runtime, "call-unopened").as_deref(),
            Some("pending")
        );
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        assert!(approvals.resolve("call-unopened", false));
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        assert_eq!(
            status(&runtime, "call-unopened").as_deref(),
            Some("declined")
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn type_draft(cx: &mut TestAppContext, chat: &Entity<ChatView>, text: &str) {
        let composer = chat.read_with(cx, |chat, _| chat.composer.clone());
        composer.update(cx, |composer, cx| composer.insert_text(text, cx));
    }

    #[gpui::test]
    fn a_typed_request_sent_as_edit_summary_applies_while_the_same_text_sent_normally_waits(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.model_configured = Some(true);
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let target =
            |cx: &mut TestAppContext| chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx));
        wait(cx, |cx| target(cx).is_some());
        assert_eq!(target(cx).as_deref(), Some("summary-1"));

        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_summary_edit(cx));
        idle(cx, &chat);
        assert!(summary_body(&runtime, &session).contains("next release"));
        assert_eq!(receipt(cx, "call-edit-1"), Some((true, false)));
        assert_eq!(status(&runtime, "call-edit-1").as_deref(), Some("applied"));

        chat.update(cx, |chat, cx| chat.undo_edit("call-edit-1".into(), cx));
        wait(cx, |cx| receipt(cx, "call-edit-1") == Some((true, true)));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);

        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_draft(cx));
        wait(cx, |_| approvals.is_pending("call-edit-2"));
        assert!(approvals.is_pending("call-edit-2"));
        assert_eq!(status(&runtime, "call-edit-2").as_deref(), Some("pending"));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        assert!(approvals.resolve("call-edit-2", false));
        idle(cx, &chat);
        assert_eq!(receipt(cx, "call-edit-2"), None);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_saved_while_the_reply_generates_waits_for_review_from_either_edit_path(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, model, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.model_configured = Some(true);
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        wait(cx, |cx| {
            chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx).is_some())
        });
        let save_while_generating = |text: &'static str| {
            let (runtime, session) = (runtime.clone(), session.clone());
            *model.0.before_edit.lock().unwrap() =
                Some(Box::new(move || save_summary(&runtime, &session, text)));
        };
        let waits = |cx: &mut TestAppContext, call: &str| {
            wait(cx, |_| {
                status(&runtime, call).is_some() && approvals.is_pending(call)
            });
            assert_eq!(status(&runtime, call).as_deref(), Some("pending"));
            assert!(approvals.resolve(call, false));
            idle(cx, &chat);
            assert_eq!(receipt(cx, call), None);
        };

        save_while_generating("Saved while typing.");
        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_summary_edit(cx));
        waits(cx, "call-edit-1");
        assert!(summary_body(&runtime, &session).contains("Saved while typing."));

        wait(cx, |cx| {
            chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx).is_some())
        });
        save_while_generating("Saved again.");
        chat.update(cx, |chat, cx| {
            chat.submit(
                "edit: shorter".into(),
                Vec::new(),
                Some("summary-1".into()),
                cx,
            )
        });
        waits(cx, "call-edit-2");
        assert!(summary_body(&runtime, &session).contains("Saved again."));

        wait(cx, |cx| {
            chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx).is_some())
        });
        let stamp = summary_snapshot(&runtime, &session).updated_at;
        let (rewriter, rewritten) = (runtime.clone(), session.clone());
        *model.0.before_edit.lock().unwrap() = Some(Box::new(move || {
            let body = anlg_tiptap::md_to_tiptap_json("Saved in the same instant.")
                .unwrap()
                .to_string();
            futures::executor::block_on(
                rewriter
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "UPDATE session_documents SET body = ? WHERE id = 'summary-1' AND session_id = ?".into(),
                                vec![serde_json::json!(body), serde_json::json!(rewritten)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }));
        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_summary_edit(cx));
        waits(cx, "call-edit-3");
        let kept = summary_snapshot(&runtime, &session);
        assert_eq!(kept.updated_at, stamp);
        assert!(kept.body.contains("Saved in the same instant."));

        wait(cx, |cx| {
            chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx).is_some())
        });
        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_summary_edit(cx));
        wait(cx, |cx| receipt(cx, "call-edit-4").is_some());
        idle(cx, &chat);
        assert_eq!(status(&runtime, "call-edit-4").as_deref(), Some("applied"));
        assert!(summary_body(&runtime, &session).contains("next release"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_edit_summary_send_keeps_its_target_through_the_queue_but_not_a_retry(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, model, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.model_configured = Some(true);
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        wait(cx, |cx| {
            chat.read_with(cx, |chat, cx| chat.summary_edit_target(cx).is_some())
        });
        send(cx, &chat, "slow first");
        wait(cx, |_| model.streaming("slow first"));
        type_draft(cx, &chat, "edit: tighten it");
        chat.update(cx, |chat, cx| chat.submit_summary_edit(cx));
        let queued = chat.read_with(cx, |chat, _| {
            chat.queue
                .iter()
                .map(|queued| queued.summary.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(queued, [Some("summary-1".into())]);
        model.release("slow first");
        wait(cx, |cx| receipt(cx, "call-edit-1").is_some());
        idle(cx, &chat);
        assert_eq!(status(&runtime, "call-edit-1").as_deref(), Some("applied"));

        chat.update(cx, |chat, cx| chat.regenerate(cx));
        wait(cx, |_| approvals.is_pending("call-edit-2"));
        assert!(approvals.is_pending("call-edit-2"));
        assert!(approvals.resolve("call-edit-2", false));
        idle(cx, &chat);
        assert_eq!(receipt(cx, "call-edit-2"), None);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn draw_all(cx: &mut TestAppContext) {
        cx.update(|cx| {
            for window in cx.windows() {
                let _ = cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx));
            }
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn show_changes_marks_the_edit_in_the_note_without_writing(cx: &mut TestAppContext) {
        use crate::application::toasts;
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        let stack = cx.update(toasts::stack);
        chat.update(cx, |chat, cx| {
            chat.set_toasts(stack.clone());
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let result = edit_summary(
            cx,
            &chat,
            &runtime,
            &session,
            "call-show",
            Some("summary-1"),
        );
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "applied"})
        );
        let saved = summary_body(&runtime, &session);
        let editor = |cx: &mut TestAppContext| {
            note.read_with(cx, |note, _| note.summary_editor_for("summary-1"))
        };
        let shows = |cx: &mut TestAppContext, body: &str| {
            draw_all(cx);
            editor(cx).is_some_and(|editor| {
                editor.read_with(cx, |editor, _| {
                    editor.is_loaded() && editor.shows_version(body, "prosemirror_json")
                })
            })
        };
        wait(cx, |cx| shows(cx, &saved));
        assert!(shows(cx, &saved));
        let stored = |runtime: &RuntimeHandle| {
            let snapshot = futures::executor::block_on(
                runtime
                    .load_document(
                        desktop_runtime::DocumentId("summary-1".into()),
                        Some(session.clone()),
                        CancellationToken::new(),
                    )
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .unwrap();
            (snapshot.body, snapshot.updated_at)
        };
        let before = stored(&runtime);
        let showing = |cx: &mut TestAppContext| {
            editor(cx).and_then(|editor| {
                editor.read_with(cx, |editor, _| editor.showing_changes().cloned())
            })
        };
        let toggle = |cx: &mut TestAppContext| {
            chat.update(cx, |chat, cx| chat.toggle_changes("call-show".into(), cx));
            cx.run_until_parked();
        };
        let toast = |cx: &mut TestAppContext, text: &str| {
            stack.read_with(cx, |stack, _| stack.showing(text))
        };

        toggle(cx);
        assert_eq!(showing(cx).as_deref(), Some("call-show"));
        assert!(editor(cx).unwrap().read_with(cx, |editor, _| {
            editor.changes_for_test() == (1, 0) && !editor.is_dirty()
        }));
        toggle(cx);
        assert_eq!(showing(cx), None);
        assert_eq!(stored(&runtime), before);
        assert!(
            editor(cx)
                .unwrap()
                .read_with(cx, |editor, _| !editor.is_dirty())
        );

        cx.update(|cx| {
            cx.default_global::<tools_view::AppliedEdits>()
                .0
                .remove("call-show")
        });
        toggle(cx);
        wait(cx, |cx| showing(cx).is_some());
        assert_eq!(showing(cx).as_deref(), Some("call-show"));
        assert_eq!(stored(&runtime), before);

        save_summary(&runtime, &session, "Edited by hand.");
        let edited = summary_body(&runtime, &session);
        wait(cx, |cx| shows(cx, &edited));
        assert!(shows(cx, &edited));
        assert_eq!(showing(cx), None);
        toggle(cx);
        assert_eq!(showing(cx), None);
        assert!(toast(
            cx,
            "The summary changed after this edit, so its changes can't be shown. Its version history keeps earlier versions."
        ));

        chat.update(cx, |chat, cx| chat.set_route(Route::Home, cx));
        toggle(cx);
        assert!(toast(cx, "Open this summary to see its changes."));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn show_changes_matches_the_note_title_after_a_rename(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let result = edit_summary(
            cx,
            &chat,
            &runtime,
            &session,
            "call-title",
            Some("summary-1"),
        );
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "applied"})
        );
        let saved = summary_body(&runtime, &session);
        let editor = |cx: &mut TestAppContext| {
            note.read_with(cx, |note, _| note.summary_editor_for("summary-1"))
        };
        let titled = |cx: &mut TestAppContext, title: &str| {
            draw_all(cx);
            editor(cx).is_some_and(|editor| {
                editor.read_with(cx, |editor, _| {
                    editor.is_loaded()
                        && editor.shows_version(&saved, "prosemirror_json")
                        && editor
                            .document_value()
                            .is_some_and(|value| value["content"][0].to_string().contains(title))
                })
            })
        };
        let showing = |cx: &mut TestAppContext| {
            editor(cx).and_then(|editor| {
                editor.read_with(cx, |editor, _| editor.showing_changes().cloned())
            })
        };
        let toggle = |cx: &mut TestAppContext| {
            chat.update(cx, |chat, cx| chat.toggle_changes("call-title".into(), cx));
            cx.run_until_parked();
        };
        wait(cx, |cx| titled(cx, "Design critique"));
        assert!(titled(cx, "Design critique"));
        toggle(cx);
        assert_eq!(showing(cx).as_deref(), Some("call-title"));

        note.update(cx, |note, cx| {
            note.edit_title_draft("Design review".into(), cx);
            note.rename(cx);
        });
        wait(cx, |cx| {
            note.read_with(cx, |note, cx| {
                !note.is_busy() && !note.has_unsaved_title(cx)
            })
        });
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        wait(cx, |cx| titled(cx, "Design review"));
        assert!(titled(cx, "Design review"));
        if showing(cx).is_none() {
            toggle(cx);
        }
        assert_eq!(showing(cx).as_deref(), Some("call-title"));
        assert!(
            editor(cx)
                .unwrap()
                .read_with(cx, |editor, _| { editor.changes_for_test() == (1, 0) })
        );
        assert_eq!(summary_body(&runtime, &session), saved);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn outcome(
        cx: &mut TestAppContext,
        result: &std::sync::mpsc::Receiver<Result<Value>>,
    ) -> Value {
        let mut output = None;
        wait(cx, |_| {
            output = result.try_recv().ok();
            output.is_some()
        });
        output.unwrap().unwrap()
    }

    fn receipt(cx: &mut TestAppContext, id: &str) -> Option<(bool, bool)> {
        cx.update(|cx| {
            cx.try_global::<tools_view::AppliedEdits>()
                .and_then(|edits| {
                    edits
                        .0
                        .get(id)
                        .map(|edit| (edit.undo.is_some(), edit.reverted))
                })
        })
    }

    fn share(runtime: &RuntimeHandle, session: &SessionId, shared: bool) {
        let id = format!("gpui.share.test.{}", session.0);
        let sql = if shared {
            "INSERT INTO app_settings (id, value_json) VALUES (?, 'true')"
        } else {
            "DELETE FROM app_settings WHERE id = ?"
        };
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![serde_json::json!(id)])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn waits_for_review(
        cx: &mut TestAppContext,
        chat: &Entity<ChatView>,
        runtime: &RuntimeHandle,
        session: &SessionId,
        call: &str,
        request: Option<&str>,
    ) -> std::sync::mpsc::Receiver<Result<Value>> {
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = edit_summary(cx, chat, runtime, session, call, request);
        wait(cx, |_| {
            status(runtime, call).is_some() && approvals.is_pending(call)
        });
        assert_eq!(status(runtime, call).as_deref(), Some("pending"));
        assert!(approvals.is_pending(call), "{call} waits for review");
        assert_eq!(summary_body(runtime, session), ORIGINAL_SUMMARY);
        result
    }

    #[gpui::test]
    fn a_summary_edit_the_turn_did_not_ask_for_waits_for_review_and_applies_without_undo(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());

        let other = waits_for_review(
            cx,
            &chat,
            &runtime,
            &session,
            "call-other",
            Some("summary-2"),
        );
        assert!(approvals.resolve("call-other", false));
        assert_eq!(
            outcome(cx, &other),
            serde_json::json!({"status": "declined"})
        );

        let plain = waits_for_review(cx, &chat, &runtime, &session, "call-plain", None);
        chat.update(cx, |chat, cx| {
            chat.review_edit("call-plain".into(), true, cx)
        });
        assert_eq!(
            outcome(cx, &plain),
            serde_json::json!({"status": "applied"})
        );
        assert!(summary_body(&runtime, &session).contains("next release"));
        assert_eq!(receipt(cx, "call-plain"), None);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_waits_for_review_while_the_note_is_shared(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        share(&runtime, &session, true);
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = waits_for_review(
            cx,
            &chat,
            &runtime,
            &session,
            "call-shared",
            Some("summary-1"),
        );
        assert!(approvals.resolve("call-shared", false));
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_requested_summary_edit_waits_for_review_while_another_window_has_a_summary_draft(
        cx: &mut TestAppContext,
    ) {
        let (directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let open = futures::executor::block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let vault = directory.path().to_path_buf();
        let runtime_view = runtime.clone();
        let second = cx.add_window(|window, cx| {
            crate::note_window::NoteWindow::new(
                runtime_view,
                open,
                vault,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let summary = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let _ = cx.update_window(second.into(), |_, window, cx| window.draw(cx).clear(cx));
                second
                    .read(cx)
                    .ok()
                    .and_then(|view| view.note().read(cx).summary_editors().first().cloned())
                    .filter(|editor| editor.read(cx).is_loaded())
            })
        };
        wait(cx, |cx| summary(cx).is_some());
        let editor = summary(cx).unwrap();
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "CREATE TRIGGER refuse_draft BEFORE UPDATE ON session_documents WHEN instr(NEW.body, 'Draft ')
                             BEGIN SELECT RAISE(ABORT, 'synthetic'); END"
                                .into(),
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
        let dirty = cx.update(|cx| {
            cx.update_window(second.into(), |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    gpui::EntityInputHandler::replace_text_in_range(
                        editor, None, "Draft ", window, cx,
                    );
                    editor.is_dirty()
                })
            })
            .unwrap()
        });
        assert!(dirty);

        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let result = waits_for_review(
            cx,
            &chat,
            &runtime,
            &session,
            "call-draft",
            Some("summary-1"),
        );
        assert!(approvals.resolve("call-draft", false));
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "declined"})
        );
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn undo_is_refused_while_the_summary_is_not_safe_to_restore(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(session.clone()), cx);
        });
        let result = edit_summary(
            cx,
            &chat,
            &runtime,
            &session,
            "call-undo",
            Some("summary-1"),
        );
        assert_eq!(
            outcome(cx, &result),
            serde_json::json!({"status": "applied"})
        );
        let applied = summary_body(&runtime, &session);
        let undo = |cx: &mut TestAppContext| {
            chat.update(cx, |chat, cx| chat.undo_edit("call-undo".into(), cx));
            wait(cx, |cx| {
                chat.read_with(cx, |chat, _| !chat.undoing.contains("call-undo"))
            });
        };

        chat.update(cx, |chat, cx| chat.set_route(Route::Home, cx));
        undo(cx);
        assert_eq!(summary_body(&runtime, &session), applied, "chat elsewhere");
        chat.update(cx, |chat, cx| {
            chat.set_route(Route::Session(session.clone()), cx)
        });

        note.update(cx, |note, cx| {
            note.lock_summaries(crate::editor::EditorReadOnlyReason::WritersPaused, cx)
        });
        undo(cx);
        assert_eq!(summary_body(&runtime, &session), applied, "writers paused");
        note.update(cx, |note, cx| note.resume_summaries(cx));

        share(&runtime, &session, true);
        undo(cx);
        assert_eq!(summary_body(&runtime, &session), applied, "shared note");
        assert_eq!(receipt(cx, "call-undo"), Some((true, false)));
        share(&runtime, &session, false);

        chat.update(cx, |chat, cx| {
            chat.undo_edit("call-undo".into(), cx);
            chat.set_route(Route::Home, cx);
        });
        wait(cx, |cx| {
            chat.read_with(cx, |chat, _| !chat.undoing.contains("call-undo"))
        });
        assert_eq!(
            summary_body(&runtime, &session),
            applied,
            "left while checking"
        );
        chat.update(cx, |chat, cx| {
            chat.set_route(Route::Session(session.clone()), cx)
        });

        undo(cx);
        assert_eq!(receipt(cx, "call-undo"), Some((true, true)));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_summary_edit_for_a_note_the_chat_is_not_showing_waits_for_review(cx: &mut TestAppContext) {
        let (_directory, runtime, _, chat) = chat_with_model(cx);
        let (session, note) = summary_note(cx, &runtime);
        chat.update(cx, |chat, cx| {
            chat.set_note(note.downgrade());
            chat.set_route(Route::Home, cx);
        });
        let approvals = cx.update(|cx| cx.global::<AiViewServices>().approvals.clone());
        let revision = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                cx.default_global::<crate::workspace::edit_review::ProposalRevision>()
                    .0
            })
        };
        let before = revision(cx);
        let result = edit_summary(
            cx,
            &chat,
            &runtime,
            &session,
            "call-summary",
            Some("summary-1"),
        );
        wait(cx, |cx| revision(cx) > before);
        assert!(revision(cx) > before);
        assert!(approvals.is_pending("call-summary"));
        assert_eq!(status(&runtime, "call-summary").as_deref(), Some("pending"));
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);

        assert!(approvals.resolve("call-summary", false));
        let mut output = None;
        wait(cx, |_| {
            output = result.try_recv().ok();
            output.is_some()
        });
        assert_eq!(
            output.unwrap().unwrap(),
            serde_json::json!({"status": "declined"})
        );
        assert_eq!(summary_body(&runtime, &session), ORIGINAL_SUMMARY);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[derive(Clone, Default)]
    struct Mic(
        Arc<Mutex<Vec<futures::channel::oneshot::Sender<Result<()>>>>>,
        Voice,
        Arc<std::sync::atomic::AtomicUsize>,
    );

    struct MicRecording(Voice, Arc<std::sync::atomic::AtomicUsize>);

    impl voice::VoiceRecording for MicRecording {
        fn stop(self: Box<Self>) -> BoxFuture<'static, Result<String>> {
            Box::new(self.0.clone()).stop()
        }
    }

    impl Drop for MicRecording {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl voice::VoiceInput for Mic {
        fn start(
            &self,
        ) -> (
            Box<dyn voice::VoiceRecording>,
            BoxFuture<'static, Result<()>>,
        ) {
            let (sender, opened) = futures::channel::oneshot::channel();
            self.0.lock().unwrap().push(sender);
            let opened = async { opened.await.unwrap_or(Err(ServiceError::Cancelled)) };
            let recording = MicRecording(self.1.clone(), self.2.clone());
            (Box::new(recording), Box::pin(opened))
        }
    }

    fn voice_phase(chat: &Entity<ChatView>, cx: &TestAppContext) -> &'static str {
        chat.read_with(cx, |chat, _| match chat.voice {
            voice::VoicePhase::Idle => "idle",
            voice::VoicePhase::Starting(..) => "starting",
            voice::VoicePhase::Recording(..) => "recording",
            voice::VoicePhase::Transcribing(_) => "transcribing",
            voice::VoicePhase::Discarding(_) => "discarding",
        })
    }

    fn voice_chat(
        backend: impl voice::VoiceInput + 'static,
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, RuntimeHandle, Entity<ChatView>) {
        let (directory, runtime, _, chat) = chat_with_model(cx);
        cx.update(|cx| cx.set_global(voice::Voice(Arc::new(backend))));
        (directory, runtime, chat)
    }

    fn voice_step(name: &str) -> voice::VoiceEvent {
        use voice::VoiceEvent::*;
        match name {
            "start" => Start,
            "opened" => Started(Ok(())),
            "failed" => Started(Err(ServiceError::Cancelled)),
            "stop" => Stop,
            "transcribed" => Transcribed(Ok("hello".into()), 0),
            "cancel" => Cancel,
            _ => unreachable!("{name}"),
        }
    }

    #[gpui::test]
    fn voice_transitions(cx: &mut TestAppContext) {
        let (_directory, runtime, chat) = voice_chat(Mic::default(), cx);
        let reach = |phase: &str| match phase {
            "idle" => &[][..],
            "starting" => &["start"][..],
            "recording" => &["start", "opened"][..],
            "transcribing" => &["start", "opened", "stop"][..],
            "discarding" => &["start", "opened", "stop", "cancel"][..],
            _ => unreachable!("{phase}"),
        };
        let table = [
            ("idle", "start", "starting"),
            ("idle", "opened", "idle"),
            ("idle", "failed", "idle"),
            ("idle", "stop", "idle"),
            ("idle", "transcribed", "idle"),
            ("idle", "cancel", "idle"),
            ("starting", "start", "starting"),
            ("starting", "opened", "recording"),
            ("starting", "failed", "idle"),
            ("starting", "stop", "starting"),
            ("starting", "transcribed", "starting"),
            ("starting", "cancel", "idle"),
            ("recording", "start", "recording"),
            ("recording", "opened", "recording"),
            ("recording", "failed", "recording"),
            ("recording", "stop", "transcribing"),
            ("recording", "transcribed", "recording"),
            ("recording", "cancel", "idle"),
            ("transcribing", "start", "transcribing"),
            ("transcribing", "opened", "transcribing"),
            ("transcribing", "failed", "transcribing"),
            ("transcribing", "stop", "transcribing"),
            ("transcribing", "transcribed", "idle"),
            ("transcribing", "cancel", "discarding"),
            ("discarding", "start", "discarding"),
            ("discarding", "opened", "discarding"),
            ("discarding", "failed", "discarding"),
            ("discarding", "stop", "discarding"),
            ("discarding", "transcribed", "idle"),
            ("discarding", "cancel", "discarding"),
        ];
        for (from, event, to) in table {
            chat.update(cx, |chat, cx| {
                chat.voice = voice::VoicePhase::Idle;
                for step in reach(from) {
                    chat.voice_event(voice_step(step), cx);
                }
            });
            assert_eq!(voice_phase(&chat, cx), from);
            chat.update(cx, |chat, cx| chat.voice_event(voice_step(event), cx));
            assert_eq!(voice_phase(&chat, cx), to, "{from} + {event}");
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn dictated_text_lands_in_the_draft(cx: &mut TestAppContext) {
        let input = Voice::default();
        let (_directory, runtime, chat) = voice_chat(input.clone(), cx);
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "recording");
        chat.update(cx, |chat, cx| chat.stop_voice(cx));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "transcribing");
        let transcript = input.0.lock().unwrap().take().unwrap();
        let _ = transcript.send(Ok("hello there".into()));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "idle");
        chat.read_with(cx, |chat, cx| {
            assert_eq!(chat.composer.read(cx).text().trim(), "hello there")
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_microphone_that_fails_to_open_shows_an_error_and_can_be_retried(cx: &mut TestAppContext) {
        use crate::application::toasts;
        const ERROR: &str = "Could not start voice input";
        let mic = Mic::default();
        let (_directory, runtime, chat) = voice_chat(mic.clone(), cx);
        let app = cx.update(toasts::install);
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        let opening = mic.0.lock().unwrap().pop().unwrap();
        let _ = opening.send(Err(ServiceError::Cancelled));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "idle");
        assert!(app.read_with(cx, |stack, _| stack.showing(ERROR)));
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        assert_eq!(voice_phase(&chat, cx), "starting");
        let opening = mic.0.lock().unwrap().pop().unwrap();
        assert!(opening.send(Ok(())).is_ok());
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "recording");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn dictation_stops_by_itself_at_the_five_minute_limit(cx: &mut TestAppContext) {
        let (_directory, runtime, chat) = voice_chat(Voice::default(), cx);
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "recording");
        chat.update(cx, |chat, _| {
            if let voice::VoicePhase::Recording(_, started, _) = &mut chat.voice {
                *started -= voice::MAX_RECORDING;
            }
        });
        assert_eq!(voice_phase(&chat, cx), "recording");
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "transcribing");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn voice_input_stays_busy_until_a_switched_away_dictation_finishes(cx: &mut TestAppContext) {
        let input = Voice::default();
        let (_directory, runtime, chat) = voice_chat(input.clone(), cx);
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        cx.run_until_parked();
        chat.update(cx, |chat, cx| {
            chat.stop_voice(cx);
            chat.new_chat(cx);
            chat.start_voice(cx);
        });
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "discarding");
        let transcript = input.0.lock().unwrap().take().unwrap();
        let _ = transcript.send(Ok("hello there".into()));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "idle");
        chat.update(cx, |chat, cx| chat.start_voice(cx));
        cx.run_until_parked();
        assert_eq!(voice_phase(&chat, cx), "recording");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn leave(chat: &mut ChatView, how: &str, cx: &mut Context<ChatView>) {
        match how {
            "new chat" => chat.new_chat(cx),
            "switch chat" => chat.select_group("other".into(), cx),
            "close" => {
                chat.set_mode(ChatMode::FloatingOpen, cx);
                chat.set_mode(ChatMode::FloatingClosed, cx);
            }
            _ => unreachable!("{how}"),
        }
    }

    #[gpui::test]
    fn leaving_the_chat_drops_the_dictation_work_of_every_phase(cx: &mut TestAppContext) {
        const ERROR: &str = "Could not transcribe voice input";
        let mic = Mic::default();
        let (_directory, runtime, chat) = voice_chat(mic.clone(), cx);
        let app = cx.update(crate::application::toasts::install);
        let dropped = || mic.2.load(Ordering::SeqCst);
        let open_mic = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            let opening = mic.0.lock().unwrap().pop().unwrap();
            let sent = opening.send(Ok(())).is_ok();
            cx.run_until_parked();
            sent
        };
        for how in ["new chat", "switch chat", "close"] {
            chat.update(cx, |chat, cx| chat.start_voice(cx));
            assert_eq!(voice_phase(&chat, cx), "starting", "{how}");
            let before = dropped();
            chat.update(cx, |chat, cx| leave(chat, how, cx));
            assert_eq!(voice_phase(&chat, cx), "idle", "{how} while starting");
            assert_eq!(dropped(), before + 1, "{how} kept the starting recording");
            assert!(!open_mic(cx), "{how} kept the stale start");
            assert_eq!(voice_phase(&chat, cx), "idle", "{how} while starting");

            chat.update(cx, |chat, cx| chat.start_voice(cx));
            assert!(open_mic(cx));
            assert_eq!(voice_phase(&chat, cx), "recording", "{how}");
            let before = dropped();
            chat.update(cx, |chat, cx| leave(chat, how, cx));
            assert_eq!(voice_phase(&chat, cx), "idle", "{how} while recording");
            assert_eq!(dropped(), before + 1, "{how} kept the recording");
            cx.executor().advance_clock(voice::MAX_RECORDING * 2);
            cx.run_until_parked();
            assert_eq!(voice_phase(&chat, cx), "idle", "{how} kept the stale tick");
            assert!(
                mic.1.0.lock().unwrap().is_none(),
                "{how} stopped a dropped recording"
            );

            for failed in [false, true] {
                chat.update(cx, |chat, cx| chat.start_voice(cx));
                assert!(open_mic(cx));
                chat.update(cx, |chat, cx| {
                    chat.stop_voice(cx);
                    leave(chat, how, cx);
                    chat.start_voice(cx);
                });
                cx.run_until_parked();
                assert_eq!(
                    voice_phase(&chat, cx),
                    "discarding",
                    "{how} while transcribing"
                );
                let transcript = mic.1.0.lock().unwrap().take().unwrap();
                let result = match failed {
                    true => Err(ServiceError::Cancelled),
                    false => Ok("hello there".into()),
                };
                let _ = transcript.send(result);
                cx.run_until_parked();
                assert_eq!(voice_phase(&chat, cx), "idle", "{how}");
                chat.read_with(cx, |chat, cx| {
                    assert!(!chat.composer.read(cx).has_content(), "{how}")
                });
                assert!(!app.read_with(cx, |stack, _| stack.showing(ERROR)), "{how}");
            }
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
