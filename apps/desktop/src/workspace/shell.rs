use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use desktop_runtime::{
    CancellationToken, Generation, LibraryPage, LibraryQuery, Reply, RuntimeHandle, RuntimeState,
    ServiceError, SessionId,
};
use futures::{
    FutureExt,
    channel::oneshot,
    future::{Either, select},
};
use gpui::{
    AnyView, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    SharedString, Subscription, Task, Window,
};

use super::{
    automations::view::{AutomationsEvent, AutomationsView},
    calendar::{CalendarFolders, CalendarOpen, CalendarTemplates, CalendarView, Clock},
    calendar_sidebar::{CalendarSidebar, CalendarSidebarEvent},
    contacts::{Contacts, ContactsEvent, Selection},
    folders_view::{FoldersEvent, FoldersView},
    library::{LibraryView, OpenNote},
    navigation::{Navigation, Route, SidebarState, SlotId},
    open_note::{NoteEvent, NoteView},
    picker::{NotePicker, PickerEvent},
    templates_view::{TemplatesEvent, TemplatesView},
};
use crate::{
    chat::{ChatView, state::ChatEvent},
    contracts::{EditorEvent, LaneContext, MeetingIntent, ProductRoute, WorkspaceEvent},
    editor::menu::EditorRequest,
    product::settings,
};

#[derive(Clone)]
pub enum WorkspaceAction {
    SidebarChanged,
    OpenShared(Arc<str>),
    OpenNoteWindow(SessionId),
    PinnedChanged(Arc<[Route]>),
    OpenFloatingPanel,
    RetryStartup,
}

pub(crate) const KEY_CONTEXT: &str = "Workspace";
const SIDEBAR_EXPANDED: &str = "sidebar_expanded";

gpui::actions!(
    workspace,
    [
        /// Makes a note and starts listening in it.
        StartMeeting,
        OpenPicker,
        ToggleChat,
        ToggleSidebar,
        GoBack,
        GoForward,
    ]
);

pub(super) enum Navigate {
    Open(Route, bool),
    Select(SlotId),
    History(bool),
}

pub(super) enum Transit {
    Idle,
    Title(Navigate),
    Memo { intent: Navigate, _save: Task<()> },
    Open(Navigate, Option<SessionId>),
    NewNote { _resume: Task<()> },
    Creating,
}

#[derive(Clone, Copy)]
enum Leave<'a> {
    Navigate,
    Close,
    Flush(Option<&'a SessionId>),
    Quit(Option<&'a SessionId>),
}

enum LeaveBlocker {
    Recording,
    Creating,
    NoteBusy,
    TitleDraft,
    SummaryDraft,
    MemoDraft,
}

pub struct WorkspaceView {
    pub(super) runtime: RuntimeHandle,
    pub(super) focus: FocusHandle,
    pub(super) library: Entity<LibraryView>,
    pub(super) note: Entity<NoteView>,
    pub(super) picker: Entity<NotePicker>,
    pub(super) calendar: Entity<CalendarView>,
    pub(super) calendar_sidebar: Entity<CalendarSidebar>,
    calendar_sync: Entity<super::calendar_accounts::CalendarSync>,
    pub(super) templates: Entity<TemplatesView>,
    pub(super) folders: Entity<FoldersView>,
    pub(super) contacts: Option<Entity<Contacts>>,
    pub(super) chat: Entity<ChatView>,
    pub(super) automations: Entity<AutomationsView>,
    pub(super) navigation: Navigation,
    pub(super) sidebar: SidebarState,
    sidebar_choice: Option<bool>,
    sidebar_load: Option<Task<()>>,
    pub(super) query: LibraryQuery,
    pub(super) page: Option<Arc<LibraryPage>>,
    generation: Generation,
    cancellation: CancellationToken,
    watch_cancel: CancellationToken,
    events_cancel: CancellationToken,
    events_loaded: Option<std::time::Instant>,
    events_watch: Option<(CancellationToken, chrono::NaiveDate)>,
    ready: bool,
    pub(super) picker_open: bool,
    pub(super) sidebar_folders: super::sidebar::SidebarFolders,
    pub(super) new_folder_focus: FocusHandle,
    pub(super) return_focus: Option<FocusHandle>,
    pub(super) resizing: bool,
    pub(super) transit: Transit,
    dock_create: Option<Task<()>>,
    pub(super) titles: HashMap<SessionId, Arc<str>>,
    pub(super) title_order: VecDeque<SessionId>,
    pub(super) dirty: HashSet<SessionId>,
    pub(super) recording: HashSet<SessionId>,
    viewer: Option<Arc<str>>,
    pub(super) route_content: Option<(Route, AnyView)>,
    pub(super) title_bar: Option<AnyView>,
    pub(super) native_startup: Option<Result<(), SharedString>>,
    pub(crate) startup_retry: FocusHandle,
    pub(super) pin_persistence: bool,
    pub(super) deletions: Vec<super::undo_delete::Pending>,
    pub(super) confirm_delete: Option<Arc<[SessionId]>>,
    automation_client: Option<super::automation_runner::AutomationClient>,
    pub(super) edit_review: Option<Entity<super::edit_review::EditReview>>,
    pub(super) star_prompt: super::star_prompt::StarPrompt,
    subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspaceEvent> for WorkspaceView {}
impl EventEmitter<WorkspaceAction> for WorkspaceView {}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub struct StartupNoteList(
    pub(super) futures::channel::oneshot::Receiver<desktop_runtime::Result<LibraryPage>>,
    pub(super) CancellationToken,
    pub(super) futures::channel::oneshot::Receiver<settings::Timeline>,
);

impl gpui::Global for StartupNoteList {}

impl StartupNoteList {
    pub fn request(runtime: &RuntimeHandle) -> Self {
        let runtime = runtime.clone();
        let cancel = CancellationToken::new();
        let read = cancel.clone();
        let (sender, receiver) = futures::channel::oneshot::channel();
        let (timeline_sender, timeline) = futures::channel::oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("startup-note-list".into())
            .spawn(move || {
                let _ = sender.send(futures::executor::block_on(read_when_open(
                    &runtime,
                    read,
                    timeline_sender,
                )));
            });
        Self(receiver, cancel, timeline)
    }

    #[cfg(debug_assertions)]
    pub fn finished(result: desktop_runtime::Result<LibraryPage>) -> Self {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let _ = sender.send(result);
        let (_, timeline) = futures::channel::oneshot::channel();
        Self(receiver, CancellationToken::new(), timeline)
    }
}

async fn read_when_open(
    runtime: &RuntimeHandle,
    cancel: CancellationToken,
    timeline: futures::channel::oneshot::Sender<settings::Timeline>,
) -> desktop_runtime::Result<LibraryPage> {
    let mut state = runtime.state();
    while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
        state.changed().await.map_err(|_| ServiceError::Closed)?;
    }
    if !cancel.is_cancelled()
        && let Ok(reply) = settings::read(runtime)
        && let Ok(rows) = reply.receive().await
        && let Ok(snapshot) = settings::decode(&rows)
    {
        let _ = timeline.send(settings::Timeline::new(&snapshot));
    }
    runtime.library(startup_query(), cancel)?.receive().await
}

fn startup_query() -> LibraryQuery {
    LibraryQuery {
        limit: u32::MAX,
        ..LibraryQuery::default()
    }
}

impl WorkspaceView {
    pub fn set_timeline_metadata(
        &mut self,
        show_folder: bool,
        show_tags: bool,
        cx: &mut Context<Self>,
    ) {
        self.library.update(cx, |library, cx| {
            library.set_metadata(show_folder, show_tags, cx)
        });
    }

    pub fn set_floating_bar_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.note
            .update(cx, |note, cx| note.set_floating_bar_enabled(enabled, cx));
    }

    pub fn set_timeline_clock(
        &mut self,
        use_24_hour_time: bool,
        timezone: Option<chrono_tz::Tz>,
        cx: &mut Context<Self>,
    ) {
        self.library.update(cx, |library, cx| {
            library.set_clock(use_24_hour_time, timezone, cx)
        });
        self.follow_events_date(cx);
        self.note.update(cx, |note, cx| {
            note.set_clock(
                super::open_note::Clock {
                    use_24_hour_time,
                    timezone,
                },
                cx,
            )
        });
        self.calendar.update(cx, |calendar, cx| {
            calendar.set_clock(
                Clock {
                    use_24_hour_time,
                    timezone,
                },
                cx,
            )
        });
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar.toggle();
        let route = self.current_route();
        if !route.custom_sidebar() && !route.note() {
            self.sidebar_choice = Some(self.sidebar.expanded);
            if self.ready {
                self.save_sidebar(self.sidebar.expanded, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn restore_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.sidebar.restore_after_layout() {
            cx.notify();
        }
    }

    fn save_sidebar(&self, expanded: bool, cx: &App) {
        let setting = crate::product::local::data::setting(SIDEBAR_EXPANDED, expanded.into());
        let write = self.runtime.submit(move |services| async move {
            services
                .executor
                .execute_transaction(vec![setting])
                .await
                .map_err(super::mutations::failure)
        });
        cx.background_executor()
            .spawn(async move {
                crate::log_err!(async { write?.receive().await }.await);
            })
            .detach();
    }

    fn watch_folders(&mut self, cx: &mut Context<Self>) {
        if let Some(expanded) = self.sidebar_choice {
            self.save_sidebar(expanded, cx);
            self.folders.update(cx, |folders, cx| folders.watch(cx));
            return;
        }
        let runtime = self.runtime.clone();
        self.sidebar_load = Some(cx.spawn(async move |this, cx| {
            let choice = crate::log_err!(
                crate::product::local::data::setting_value(&runtime, SIDEBAR_EXPANDED.into()).await
            )
            .flatten();
            let _ = this.update(cx, |this, cx| {
                if this.sidebar_choice.is_none()
                    && let Some(serde_json::Value::Bool(expanded)) = choice
                {
                    this.sidebar_choice = Some(expanded);
                    this.sidebar.set_library_expanded(expanded);
                    cx.notify();
                }
                this.folders.update(cx, |folders, cx| folders.watch(cx));
            });
        }));
    }

    pub fn sidebar_expanded(&self) -> bool {
        self.sidebar.expanded
    }

    pub fn run_automations(
        &mut self,
        trigger: super::automation_runner::Trigger,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        let runtime = self.runtime.clone();
        crate::product::local::webhooks::dispatch(&runtime, trigger, session.clone());
        let client = self.automation_client.clone();
        let starters = super::automation_runner::run_starters(
            &runtime,
            trigger,
            session.clone(),
            client.clone(),
        );
        let reply =
            super::automation_runner::matching_workflows(&runtime, trigger, session.clone());
        cx.spawn(async move |this, cx| {
            let result = async {
                let mut messages = match starters {
                    Ok(reply) => reply
                        .receive()
                        .await
                        .unwrap_or_else(|error| vec![error.to_string()]),
                    Err(error) => vec![error.to_string()],
                };
                let workflows = reply?.receive().await?;
                for id in workflows {
                    let result = super::automation_runner::run(
                        &runtime,
                        id,
                        session.clone(),
                        client.clone(),
                    )?
                    .receive()
                    .await;
                    messages.push(match result {
                        Ok(detail) => detail,
                        Err(error) => error.to_string(),
                    });
                }
                Ok::<_, desktop_runtime::ServiceError>(messages.join(" · "))
            }
            .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(message) if !message.is_empty() => crate::application::toasts::info(message, cx),
                Err(error) => this.set_status(error.to_string(), cx),
                _ => {}
            });
        })
        .detach();
    }
    pub fn set_native_startup(
        &mut self,
        outcome: Result<(), SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.native_startup = Some(outcome);
        cx.notify();
    }

    pub fn set_calendar_accounts(
        &mut self,
        accounts: Option<Arc<dyn super::calendar_accounts::CalendarAccounts>>,
        cx: &mut Context<Self>,
    ) {
        self.calendar_sync
            .update(cx, |sync, cx| sync.set_services(accounts, cx));
    }

    pub fn sync_calendars(&mut self, cx: &mut Context<Self>) {
        self.calendar_sync.update(cx, |sync, cx| sync.schedule(cx));
    }

    pub fn automation_client(&self) -> Option<super::automation_runner::AutomationClient> {
        self.automation_client.clone()
    }

    pub fn set_automation_client(
        &mut self,
        client: Option<super::automation_runner::AutomationClient>,
        cx: &mut Context<Self>,
    ) {
        self.automation_client = client.clone();
        self.note
            .update(cx, |note, _| note.set_automation_client(client.clone()));
        self.automations
            .update(cx, |automations, cx| automations.set_client(client, cx));
    }

    pub fn integrations_changed(&mut self, cx: &mut Context<Self>) {
        self.automations
            .update(cx, |automations, cx| automations.refresh_connections(cx));
    }

    pub fn refresh_calendar_accounts(&mut self, cx: &mut Context<Self>) {
        self.calendar_sync
            .update(cx, |sync, cx| sync.refresh_accounts(cx));
    }
    pub fn new(
        context: LaneContext,
        ready: Reply<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let library = cx.new(LibraryView::new);
        let note = cx.new(|cx| NoteView::new(context.runtime.clone(), window, cx));
        let picker = cx.new(|cx| NotePicker::new(context.runtime.clone(), cx));
        let calendar_sync = cx.new(|_| super::calendar_accounts::CalendarSync::new());
        let calendar =
            cx.new(|cx| CalendarView::new(context.runtime.clone(), calendar_sync.clone(), cx));
        let calendar_sidebar =
            cx.new(|cx| CalendarSidebar::new(context.runtime.clone(), calendar_sync.clone(), cx));
        let templates = cx.new(|cx| TemplatesView::new(context.runtime.clone(), cx));
        let folders = cx.new(|cx| FoldersView::new(context.runtime.clone(), cx));
        let templates_subscription = cx.subscribe(&templates, |this, _, event, cx| match event {
            TemplatesEvent::Back => this.leave_overlay(cx),
            TemplatesEvent::Product(route) => cx.emit(WorkspaceEvent::Product(route.clone())),
            TemplatesEvent::Navigate(route) => {
                this.navigate(Navigate::Open(route.clone(), false), cx)
            }
        });
        let automations = cx.new(|cx| AutomationsView::new(context.runtime.clone(), cx));
        let automations_subscription =
            cx.subscribe(&automations, |this, _, event, cx| match event {
                AutomationsEvent::Back => this.leave_overlay(cx),
                AutomationsEvent::Product(route) => cx.emit(WorkspaceEvent::Product(route.clone())),
                AutomationsEvent::Navigate(route) => {
                    this.navigate(Navigate::Open(route.clone(), false), cx)
                }
            });
        let folders_subscription = cx.subscribe(&folders, |this, _, event, cx| match event {
            FoldersEvent::HasFolders(has_folders) => {
                if this.sidebar_choice.is_none() {
                    this.sidebar.set_library_expanded(*has_folders);
                    cx.notify();
                }
            }
            FoldersEvent::Back => this.leave_overlay(cx),
            FoldersEvent::SignIn => cx.emit(WorkspaceEvent::Product(ProductRoute::Account)),
            FoldersEvent::Navigate(route) => {
                this.navigate(Navigate::Open(route.clone(), false), cx)
            }
            FoldersEvent::OpenNote(id) => this.open_folder_note(id.clone(), cx),
            FoldersEvent::NewNote(folder) => this.create_note(false, None, folder.clone(), cx),
        });
        let workspace = cx.weak_entity();
        let leading: AnyView = cx
            .new(|_| super::sidebar::TitleBarLeading(workspace.clone()))
            .into();
        note.update(cx, |note, _| note.set_title_bar(leading.clone()));
        folders.update(cx, |folders, _| folders.set_title_bar(leading.clone()));
        let title_bar = Some(leading);
        let chat = cx.new(|cx| ChatView::new(context.runtime.clone(), workspace, cx));
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let open_subscription = cx.subscribe(&library, |this, _, event: &OpenNote, cx| {
            this.handle_note(event, cx)
        });
        let forward_subscription = cx.subscribe(&note, |_, _, event: &WorkspaceEvent, cx| {
            cx.emit(event.clone())
        });
        let summary_links = cx.subscribe(&note, |this, _, event: &EditorEvent, cx| match event {
            EditorEvent::OpenLink(url)
                if url.starts_with("https://")
                    || url.starts_with("http://")
                    || url.starts_with("mailto:") =>
            {
                cx.open_url(url)
            }
            EditorEvent::OpenLink(_) => this.set_status(
                "This link scheme is not supported by the native preview.".into(),
                cx,
            ),
            EditorEvent::MentionHuman(id) => this.open_route(Route::Human(id.0.clone()), false, cx),
            _ => {}
        });
        let summary_requests =
            cx.subscribe(
                &note,
                |this, _, request: &EditorRequest, cx| match request {
                    EditorRequest::OpenSession(id) => {
                        this.open_session(SessionId(id.clone().into()), cx)
                    }
                    EditorRequest::OpenOrganization(id) => {
                        this.open_route(Route::Organization(id.clone().into()), false, cx)
                    }
                    EditorRequest::OpenTask(route) => this.open_route(route.clone(), true, cx),
                    EditorRequest::MentionSearch { .. } => {}
                },
            );
        let note_subscription = cx.subscribe(&note, |this, _, event: &NoteEvent, cx| match event {
            NoteEvent::Opened(session) => {
                this.cache_title(session.summary.id.clone(), session.summary.title.clone());
                this.reload(cx);
                this.picker.update(cx, |picker, cx| {
                    picker.remember(session.summary.id.clone(), cx)
                });
                match this.transit(Transit::Idle) {
                    Transit::Open(intent, start) => {
                        this.apply_navigation(intent, cx);
                        if let Some(session_id) = start.filter(|id| *id == session.summary.id) {
                            cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Start { session_id }));
                        }
                    }
                    other => _ = this.transit(other),
                }
                cx.notify();
            }
            NoteEvent::TitleUpdated(session) => {
                this.cache_title(session.summary.id.clone(), session.summary.title.clone());
                this.reload(cx);
                match this.transit(Transit::Idle) {
                    Transit::Title(intent) => this.navigate(intent, cx),
                    other => _ = this.transit(other),
                }
                cx.notify();
            }
            NoteEvent::Request(request) => this.handle_note(request, cx),
            NoteEvent::OpenTemplates => this.navigate(Navigate::Open(Route::Templates, false), cx),
            NoteEvent::Open(route) => this.open_route(route.clone(), true, cx),
            NoteEvent::OpenFloatingPanel => cx.emit(WorkspaceAction::OpenFloatingPanel),
            NoteEvent::OpenReview(id) => {
                this.navigate(Navigate::Open(Route::Edit(id.clone()), true), cx)
            }
            NoteEvent::RenameFailed | NoteEvent::Failed => {
                _ = matches!(this.transit, Transit::Title(_) | Transit::Open(..))
                    .then(|| this.transit(Transit::Idle));
                if matches!(event, NoteEvent::Failed) {
                    this.set_status(
                        "Could not open the destination. The current tab is unchanged.".into(),
                        cx,
                    );
                }
            }
        });
        let picker_subscription = cx.subscribe_in(
            &picker,
            window,
            |this, _, event: &PickerEvent, window, cx| {
                this.picker_open = false;
                if let Some(focus) = this.return_focus.take() {
                    focus.focus(window, cx);
                }
                if let PickerEvent::Open(route, new_tab) = event {
                    this.navigate(Navigate::Open(route.clone(), *new_tab), cx);
                }
                cx.notify();
            },
        );
        let calendar_subscription = cx.subscribe(&calendar, |this, _, event: &CalendarOpen, cx| {
            this.open_session(event.0.clone(), cx);
        });
        let calendar_note_subscription = cx
            .subscribe(&calendar, |this, _, event: &OpenNote, cx| {
                this.handle_note(event, cx)
            });
        let calendar_folders_subscription = cx
            .subscribe(&calendar, |this, _, _: &CalendarFolders, cx| {
                this.open_route(Route::Folders, true, cx)
            });
        let calendar_templates_subscription = cx
            .subscribe(&calendar, |this, _, _: &CalendarTemplates, cx| {
                this.open_route(Route::Templates, true, cx)
            });
        let calendar_sidebar_subscription = cx.subscribe(
            &calendar_sidebar,
            |this, _, event: &CalendarSidebarEvent, cx| match event {
                CalendarSidebarEvent::Back => this.leave_overlay(cx),
                CalendarSidebarEvent::Connect => {
                    if this.may_leave(Leave::Navigate, cx) {
                        cx.emit(WorkspaceEvent::Product(ProductRoute::Calendar));
                    }
                }
            },
        );
        let mut startup_list = cx
            .has_global::<StartupNoteList>()
            .then(|| cx.remove_global::<StartupNoteList>());
        let first_page = match startup_list.as_mut().map(|list| list.0.try_recv()) {
            None | Some(Ok(None)) => None,
            Some(Ok(Some(Ok(page)))) => {
                crate::startup_timing::mark("library_loaded");
                let timeline = startup_list
                    .take()
                    .and_then(|mut list| list.2.try_recv().ok().flatten());
                let page = Arc::new(page);
                library.update(cx, |library, cx| {
                    if let Some(timeline) = timeline {
                        library.set_clock(timeline.use_24_hour_time, timeline.timezone, cx);
                        library.set_metadata(timeline.show_folder, timeline.show_tags, cx);
                    }
                    library.set_page(page.clone(), cx)
                });
                Some(page)
            }
            Some(_) => {
                startup_list = None;
                None
            }
        };
        let first_frame = first_page.is_some();
        cx.spawn(async move |this, cx| {
            let result = ready.receive().await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    crate::startup_timing::mark("runtime_ready");
                    this.ready = true;
                    match startup_list {
                        Some(list) => this.show_startup_list(list, cx),
                        None if first_frame => {}
                        None => this.reload(cx),
                    }
                    this.picker.update(cx, |picker, cx| picker.load(cx));
                    this.watch(cx);
                    this.watch_events(cx);
                    this.watch_folders(cx);
                    this.watch_star_prompt(cx);
                    this.tick(cx);
                }
                Err(error) => {
                    crate::application::lock::library_failed(cx);
                    this.set_status(format!("Could not open the isolated library: {error}"), cx)
                }
            });
        })
        .detach();
        let mut navigation = Navigation::default();
        navigation.open(Route::Home, true, false);
        Self {
            runtime: context.runtime,
            focus,
            library,
            note,
            picker,
            calendar,
            calendar_sidebar,
            calendar_sync,
            templates,
            folders,
            contacts: None,
            chat,
            automations,
            navigation,
            sidebar: SidebarState::empty(),
            sidebar_choice: None,
            sidebar_load: None,
            query: startup_query(),
            page: first_page,
            generation: Generation::default(),
            cancellation: CancellationToken::new(),
            watch_cancel: CancellationToken::new(),
            events_cancel: CancellationToken::new(),
            events_loaded: None,
            events_watch: None,
            ready: false,
            picker_open: false,
            sidebar_folders: Default::default(),
            new_folder_focus: cx.focus_handle().tab_stop(true),
            return_focus: None,
            resizing: false,
            transit: Transit::Idle,
            dock_create: None,
            titles: HashMap::new(),
            title_order: VecDeque::new(),
            dirty: HashSet::new(),
            recording: HashSet::new(),
            viewer: None,
            route_content: None,
            title_bar,
            native_startup: None,
            startup_retry: cx.focus_handle().tab_stop(true),
            pin_persistence: false,
            deletions: Vec::new(),
            confirm_delete: None,
            edit_review: None,
            star_prompt: super::star_prompt::StarPrompt::new(cx),
            automation_client: None,
            subscriptions: vec![
                open_subscription,
                forward_subscription,
                summary_links,
                summary_requests,
                note_subscription,
                picker_subscription,
                calendar_subscription,
                calendar_sidebar_subscription,
                calendar_folders_subscription,
                calendar_templates_subscription,
                calendar_note_subscription,
                templates_subscription,
                automations_subscription,
                folders_subscription,
            ],
        }
    }

    pub fn set_status(&mut self, message: String, cx: &mut Context<Self>) {
        crate::application::toasts::error(message, cx);
    }

    pub(crate) fn handle_note(&mut self, event: &OpenNote, cx: &mut Context<Self>) {
        let Some(authenticated) = super::note_lock::guard(event, cx) else {
            return self.handle_unlocked_note(event, cx);
        };
        let event = event.clone();
        cx.spawn(async move |this, cx| {
            if authenticated.await {
                let _ = this.update(cx, |this, cx| this.handle_unlocked_note(&event, cx));
            }
        })
        .detach();
    }

    fn handle_unlocked_note(&mut self, event: &OpenNote, cx: &mut Context<Self>) {
        match event {
            OpenNote::Current(id) => self.open_session(id.clone(), cx),
            OpenNote::Calendar => self.navigate(Navigate::Open(Route::Calendar, true), cx),
            OpenNote::StopListening(session_id) => {
                let sessions = vec![session_id.clone()];
                cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Stop { sessions }));
            }
            OpenNote::Event(event) => {
                if !self.may_leave(Leave::Navigate, cx) || self.library.read(cx).opening.is_some() {
                    return;
                }
                let (event, viewer) = (Arc::<str>::from(&**event), self.viewer.clone());
                let reply = super::calendar::open_event(&self.runtime, event.clone(), viewer);
                self.library.update(cx, |library, cx| {
                    library.set_opening(Some(event.clone()), cx)
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = async { reply?.receive().await }.await;
                    let _ = this.update(cx, |this, cx| {
                        let current = this.library.update(cx, |view, cx| {
                            cx.notify();
                            view.opening.take_if(|o| Arc::ptr_eq(o, &event)).is_some()
                        });
                        let held = matches!(this.transit, Transit::Title(_) | Transit::Memo { .. });
                        match result {
                            Ok(id) if current && !held => this.open_session(id, cx),
                            Err(error) if current => {
                                this.set_status(format!("Could not open event: {error}"), cx)
                            }
                            _ => {}
                        }
                    });
                })
                .detach();
            }
            OpenNote::Window(id) => {
                if self.may_leave(Leave::Navigate, cx) {
                    cx.emit(WorkspaceAction::OpenNoteWindow(id.clone()));
                }
            }
            OpenNote::Ignore(kind, id) => {
                let reply = super::timeline::ignore(&self.runtime, *kind, id.clone());
                cx.spawn(async move |this, cx| {
                    if let Err(error) = async { reply?.receive().await }.await {
                        let _ = this.update(cx, |this, cx| {
                            this.set_status(format!("Could not delete event: {error}"), cx);
                        });
                    }
                })
                .detach();
            }
            OpenNote::Reveal(id) => {
                let reply = super::notes::directory(&self.runtime, id.clone());
                let job = cx.background_executor().spawn(async move {
                    let path = reply?.receive().await?;
                    crate::platform::os::open(path).map_err(super::mutations::failure)
                });
                cx.spawn(async move |this, cx| {
                    if let Err(error) = job.await {
                        let _ = this.update(cx, |this, cx| {
                            this.set_status(format!("Could not show note folder: {error}"), cx);
                        });
                    }
                })
                .detach();
            }
            OpenNote::Delete(ids) => {
                if self.any_session_versions_busy(ids, cx) {
                    self.set_status(
                        "Finish resolving or restoring this note before deleting it.".into(),
                        cx,
                    );
                    return;
                }
                self.delete_notes(ids, false, cx);
            }
            OpenNote::DeleteSelected(ids) => {
                if self.any_session_versions_busy(ids, cx) {
                    self.set_status(
                        "Finish resolving or restoring this note before deleting it.".into(),
                        cx,
                    );
                    return;
                }
                self.request_delete_selected(ids.clone(), cx);
            }
            OpenNote::Move {
                ids,
                folder,
                create,
            } => self.move_notes(ids.clone(), folder.clone(), *create, cx),
        }
    }

    fn move_notes(
        &mut self,
        ids: Arc<[SessionId]>,
        folder: Arc<str>,
        create: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.may_leave(Leave::Navigate, cx) {
            return;
        }
        if ids.iter().any(|id| self.recording.contains(id)) {
            self.set_status("Stop the recording before moving this note.".into(), cx);
            return;
        }
        let saving = cx
            .try_global::<crate::meeting::MeetingServices>()
            .is_some_and(|services| ids.iter().any(|id| services.capture.is_active(id)));
        if saving {
            self.set_status(
                "Wait for the recording to finish saving before moving this note.".into(),
                cx,
            );
            return;
        }
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result = super::folder_picker::move_notes(&runtime, ids, folder, create).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.reload(cx),
                    Err(error) => this.set_status(format!("Could not move the note: {error}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn chat(&self) -> &Entity<ChatView> {
        &self.chat
    }

    pub fn note(&self) -> &Entity<NoteView> {
        &self.note
    }

    pub fn editable_summary_shown(&self, cx: &gpui::App) -> bool {
        self.note.read(cx).editable_summary_shown()
    }

    pub fn close_route(&mut self, route: &Route, cx: &mut Context<Self>) {
        let slots = self
            .navigation
            .tabs
            .iter()
            .filter(|tab| &tab.route == route)
            .map(|tab| tab.slot)
            .collect::<Vec<_>>();
        if slots.is_empty() {
            return;
        }
        for slot in slots {
            self.navigation.close(slot);
        }
        if self.navigation.tabs.is_empty() {
            self.navigation.open(Route::Home, true, false);
        }
        if let Some(Route::Session(id)) = self.navigation.current().map(|tab| tab.route.clone())
            && self.note.read(cx).session_id() != Some(&id)
        {
            self.note.update(cx, |note, cx| note.open(id, cx));
        }
        self.sync_route(cx);
        cx.notify();
    }

    pub fn shown_summary(&self, cx: &gpui::App) -> Option<Arc<str>> {
        self.note.read(cx).shown_summary()
    }

    pub fn current_route(&self) -> Route {
        self.navigation
            .current()
            .map(|tab| tab.route.clone())
            .unwrap_or(Route::Home)
    }

    pub(crate) fn visible_session(&self, cx: &App) -> Option<SessionId> {
        let Route::Session(session) = self.current_route() else {
            return None;
        };
        (matches!(self.transit, Transit::Idle)
            && self.library.read(cx).opening.is_none()
            && self.note.read(cx).session_id() == Some(&session))
        .then_some(session)
    }

    pub fn open_native_route(&mut self, route: Route, cx: &mut Context<Self>) {
        self.navigate(Navigate::Open(route, false), cx);
    }

    pub fn set_editor_content(
        &mut self,
        session_id: &SessionId,
        content: AnyView,
        cx: &mut Context<Self>,
    ) {
        self.note
            .update(cx, |note, cx| note.set_content(session_id, content, cx));
    }

    pub(crate) fn title_bar(&self) -> Option<AnyView> {
        self.title_bar.clone()
    }

    pub fn set_route_content(&mut self, route: Route, content: AnyView, cx: &mut Context<Self>) {
        if self
            .navigation
            .current()
            .is_some_and(|tab| tab.route == route)
        {
            self.route_content = Some((route, content));
            cx.notify();
        }
    }

    pub fn set_session_dirty(&mut self, id: SessionId, dirty: bool, cx: &mut Context<Self>) {
        if dirty && matches!(self.transit, Transit::Title(_) | Transit::Open(..)) {
            self.transit(Transit::Idle);
            self.note.update(cx, |note, _| note.cancel_open());
            self.set_status(
                "Navigation was cancelled to preserve newer edits.".into(),
                cx,
            );
        }
        if dirty {
            self.dirty.insert(id);
        } else {
            self.dirty.remove(&id);
        }
        cx.notify();
    }

    pub fn set_recording(&mut self, id: SessionId, active: bool, cx: &mut Context<Self>) {
        self.library.update(cx, |library, cx| {
            library.set_recording(id.clone(), active, cx)
        });
        if active {
            self.recording.insert(id);
        } else {
            self.recording.remove(&id);
        }
        cx.notify();
    }

    pub fn set_viewer(&mut self, viewer: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.viewer == viewer {
            return;
        }
        self.viewer = viewer.clone();
        self.set_automation_client(None, cx);
        self.picker
            .update(cx, |picker, cx| picker.set_viewer(viewer.clone(), cx));
        self.calendar
            .update(cx, |calendar, _| calendar.viewer = viewer.clone());
        self.calendar_sidebar.update(cx, |sidebar, cx| {
            sidebar.set_signed_in(viewer.is_some(), cx)
        });
        self.templates.update(cx, |templates, cx| {
            templates.set_signed_in(viewer.is_some(), cx)
        });
        self.folders.update(cx, |folders, cx| {
            folders.set_signed_in(viewer.is_some(), cx)
        });
        if let Some(contacts) = &self.contacts {
            contacts.update(cx, |contacts, cx| contacts.set_viewer(viewer.clone(), cx));
        }
    }

    pub fn set_calendar_week_start(&mut self, week_start: u8, cx: &mut Context<Self>) {
        self.calendar
            .update(cx, |calendar, cx| calendar.set_week_start(week_start, cx));
    }

    pub fn set_pin_persistence(&mut self, enabled: bool) {
        self.pin_persistence = enabled;
    }

    fn cache_title(&mut self, id: SessionId, title: Arc<str>) {
        self.title_order.retain(|cached| cached != &id);
        self.title_order.push_back(id.clone());
        self.titles.insert(id, title);
        if self.title_order.len() > 512
            && let Some(oldest) = self.title_order.pop_front()
        {
            self.titles.remove(&oldest);
        }
    }

    pub fn open_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.navigate(Navigate::Open(Route::Session(id), false), cx);
    }

    pub fn open_route(&mut self, route: Route, new_slot: bool, cx: &mut Context<Self>) {
        self.navigate(Navigate::Open(route, new_slot), cx);
    }

    pub fn restore_pinned(&mut self, routes: &[Route], cx: &mut Context<Self>) {
        let active = self.navigation.active;
        for route in routes.iter().filter(|route| route.persistent_pin()) {
            let slot = self
                .navigation
                .tabs
                .iter()
                .find(|tab| tab.route.same_resource(route))
                .map(|tab| tab.slot)
                .unwrap_or_else(|| self.navigation.open(route.clone(), true, false));
            self.navigation.pin(slot, true);
        }
        self.navigation.active = active
            .filter(|slot| self.navigation.tabs.iter().any(|tab| tab.slot == *slot))
            .or_else(|| {
                self.navigation
                    .tabs
                    .iter()
                    .find(|tab| tab.route == Route::Home)
                    .map(|tab| tab.slot)
            });
        cx.notify();
    }

    fn any_session_versions_busy(&self, ids: &[SessionId], cx: &App) -> bool {
        let note = self.note.read(cx);
        if note.is_versions_busy() && note.session_id().is_some_and(|id| ids.contains(id)) {
            return true;
        }
        cx.windows().into_iter().any(|window| {
            window
                .downcast::<crate::note_window::NoteWindow>()
                .and_then(|window| window.read(cx).ok().map(|view| view.note()))
                .is_some_and(|note| {
                    let note = note.read(cx);
                    note.is_versions_busy() && note.session_id().is_some_and(|id| ids.contains(id))
                })
        })
    }

    pub fn save_pending(&mut self, cx: &mut Context<Self>) -> Task<desktop_runtime::Result<()>> {
        self.templates
            .update(cx, |templates, cx| templates.flush(cx))
    }

    pub fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        self.may_leave(Leave::Close, cx)
    }

    pub fn can_flush_to_close(
        &mut self,
        mounted_editor: Option<&SessionId>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.may_leave(Leave::Quit(mounted_editor), cx)
    }

    pub fn can_flush_drafts_to_close(
        &mut self,
        mounted_editor: Option<&SessionId>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.may_leave(Leave::Flush(mounted_editor), cx)
    }

    fn leave_blocker(&self, leave: Leave, cx: &App) -> Option<LeaveBlocker> {
        let note = self.note.read(cx);
        let flushed = match leave {
            Leave::Navigate | Leave::Close => None,
            Leave::Flush(mounted) | Leave::Quit(mounted) => Some(mounted),
        };
        if matches!(leave, Leave::Close | Leave::Quit(_)) && !self.recording.is_empty() {
            Some(LeaveBlocker::Recording)
        } else if matches!(self.transit, Transit::Creating) {
            Some(LeaveBlocker::Creating)
        } else if note.is_busy() {
            Some(LeaveBlocker::NoteBusy)
        } else if note.has_unsaved_title(cx) {
            Some(LeaveBlocker::TitleDraft)
        } else if flushed.is_none() && note.has_unsaved_summary(cx) {
            Some(LeaveBlocker::SummaryDraft)
        } else if self
            .dirty
            .iter()
            .any(|id| flushed.is_none_or(|mounted| mounted != Some(id)))
        {
            Some(LeaveBlocker::MemoDraft)
        } else {
            None
        }
    }

    fn may_leave(&mut self, leave: Leave, cx: &mut Context<Self>) -> bool {
        let status = match self.leave_blocker(leave, cx) {
            None => return true,
            Some(LeaveBlocker::Recording) => {
                "Stop recording and finish saving before closing the window."
            }
            Some(_) => "Save or restore unsaved edits before closing or changing tabs.",
        };
        self.sidebar_folders.reading = None;
        self.set_status(status.into(), cx);
        false
    }

    fn destination(&self, intent: &Navigate) -> Option<Route> {
        match intent {
            Navigate::Open(route, _) => Some(route.clone()),
            Navigate::Select(slot) => self
                .navigation
                .tabs
                .iter()
                .find(|tab| tab.slot == *slot)
                .map(|tab| tab.route.clone()),
            Navigate::History(forward) => self.navigation.history_target(*forward),
        }
    }

    pub(super) fn close_current(&mut self, cx: &mut Context<Self>) {
        let Some(slot) = self.navigation.active else {
            return;
        };
        if !self.may_leave(Leave::Navigate, cx) {
            return;
        }
        self.navigation.close(slot);
        if self.navigation.tabs.is_empty() {
            self.navigation.open(Route::Home, true, false);
        }
        let Some(active) = self.navigation.active else {
            return;
        };
        match self.navigation.current().map(|tab| tab.route.clone()) {
            Some(Route::Session(id)) => {
                self.transit(Transit::Open(Navigate::Select(active), None));
                self.note.update(cx, |note, cx| note.open(id, cx));
            }
            _ => self.sync_route(cx),
        }
        cx.notify();
    }

    fn transit(&mut self, next: Transit) -> Transit {
        std::mem::replace(&mut self.transit, next)
    }

    pub(super) fn navigate(&mut self, intent: Navigate, cx: &mut Context<Self>) {
        _ = matches!(self.transit, Transit::NewNote { .. } | Transit::Memo { .. })
            .then(|| self.transit(Transit::Idle));
        if self.note.read(cx).is_versions_busy() {
            self.sidebar_folders.reading = None;
            self.set_status(
                "Finish resolving or restoring this note before changing tabs.".into(),
                cx,
            );
            return;
        }
        if !matches!(self.transit, Transit::Creating) && self.note.read(cx).has_unsaved_title(cx) {
            self.transit(Transit::Title(intent));
            cx.notify();
            self.note.update(cx, |note, cx| note.rename(cx));
        } else if let Some(LeaveBlocker::MemoDraft) = self.leave_blocker(Leave::Navigate, cx)
            && let Some((_, editor)) = self.note.read(cx).dirty_memo(cx)
        {
            let flush = editor.update(cx, |editor, _| editor.flush());
            let _save = cx.spawn(async move |this, cx| {
                let saved = matches!(flush.await, Ok(Ok(())));
                let _ = this.update(cx, |this, cx| match (this.transit(Transit::Idle), saved) {
                    (Transit::Memo { intent, .. }, true) => this.navigate(intent, cx),
                    _ => _ = this.may_leave(Leave::Navigate, cx),
                });
            });
            self.transit(Transit::Memo { intent, _save });
        } else if self.may_leave(Leave::Navigate, cx)
            && let Some(route) = self.destination(&intent)
        {
            self.library
                .update(cx, |library, cx| library.set_opening(None, cx));
            self.note.update(cx, |note, _| note.cancel_open());
            if let Route::Session(id) = &route
                && self.current_route() != route
            {
                self.transit(Transit::Open(intent, None));
                if matches!(self.current_route(), Route::Session(_)) {
                    cx.notify();
                }
                self.note.update(cx, |note, cx| note.open(id.clone(), cx));
            } else {
                self.transit(Transit::Idle);
                self.apply_navigation(intent, cx);
            }
        }
    }

    fn apply_navigation(&mut self, intent: Navigate, cx: &mut Context<Self>) {
        match intent {
            Navigate::Open(route, new_slot) => {
                if let Some(view) = route.analytics_view() {
                    crate::telemetry::track("tab_opened", &[("view", serde_json::json!(view))]);
                }
                let protect = self.navigation.current().is_some_and(
                    |tab| matches!(&tab.route, Route::Session(id) if self.recording.contains(id)),
                );
                self.navigation.open(route, new_slot, protect);
            }
            Navigate::Select(slot) => {
                self.navigation.select(slot);
            }
            Navigate::History(forward) => {
                self.navigation.travel(forward);
            }
        }
        self.sync_route(cx);
    }

    pub(super) fn sync_route(&mut self, cx: &mut Context<Self>) {
        let route = self
            .navigation
            .current()
            .map(|tab| tab.route.clone())
            .unwrap_or(Route::Home);
        self.sidebar.set_route(&route);
        self.keep_sidebar_for_folder_note(&route);
        self.chat
            .update(cx, |chat, cx| chat.set_route(route.clone(), cx));
        self.library.update(cx, |library, cx| {
            library.set_active(
                match &route {
                    Route::Session(id) => Some(id.clone()),
                    _ => None,
                },
                cx,
            )
        });
        self.route_content = None;
        if !matches!(&route, Route::Edit(id) if self.edit_review.as_ref().is_some_and(|review| review.read(cx).id == *id))
        {
            self.edit_review = None;
        }
        if let Route::Task(key) = &route {
            let view = cx.new(|cx| super::task::TaskView::new(&self.runtime, key, cx));
            self.route_content = Some((route.clone(), view.into()));
        }
        let calendar_route = route == Route::Calendar;
        self.calendar.update(cx, |calendar, cx| {
            if calendar_route {
                calendar.activate(cx);
            } else {
                calendar.suspend();
            }
        });
        self.calendar_sidebar.update(cx, |sidebar, cx| {
            if calendar_route {
                sidebar.activate(cx);
            } else {
                sidebar.suspend();
            }
        });
        let templates_route = route == Route::Templates;
        self.templates.update(cx, |templates, cx| {
            if templates_route {
                templates.activate(cx);
            } else {
                templates.suspend(cx);
            }
        });
        if !matches!(route, Route::Folders | Route::Folder(_)) {
            self.folders.update(cx, |folders, cx| folders.suspend(cx));
        }
        self.sync_contacts(&route, cx);
        let automations_route = route == Route::Automations;
        self.automations.update(cx, |automations, cx| {
            if automations_route {
                automations.activate(cx);
            } else {
                automations.suspend(cx);
            }
        });
        let folder = match &route {
            Route::Folder(id) => Some(id.clone()),
            _ => None,
        };
        self.folders
            .update(cx, |folders, cx| folders.set_route(folder, cx));
        match &route {
            Route::Settings(section) => cx.emit(WorkspaceEvent::Product(match section.as_ref() {
                "billing" => ProductRoute::Billing,
                "permissions" => ProductRoute::Permissions,
                "sync" => ProductRoute::CloudSync,
                "imports" => ProductRoute::Import,
                _ => ProductRoute::Settings,
            })),
            Route::Onboarding => cx.emit(WorkspaceEvent::Product(ProductRoute::Onboarding)),
            Route::SharedSession(id) => cx.emit(WorkspaceAction::OpenShared(id.clone())),
            _ => {}
        }
        self.titles.retain(|id, _| {
            self.navigation
                .tabs
                .iter()
                .any(|tab| tab.route == Route::Session(id.clone()))
        });
        cx.notify();
    }

    fn sync_contacts(&mut self, route: &Route, cx: &mut Context<Self>) {
        let selection = match route {
            Route::Contacts => None,
            Route::Human(id) => Some(Selection::Person(id.to_string().into())),
            Route::Organization(id) => Some(Selection::Organization(id.to_string().into())),
            _ => {
                if let Some(contacts) = &self.contacts {
                    contacts.update(cx, |contacts, _| contacts.suspend());
                }
                return;
            }
        };
        let contacts = match &self.contacts {
            Some(contacts) => contacts.clone(),
            None => {
                let contacts = cx.new(|cx| Contacts::new(self.runtime.clone(), cx));
                contacts.update(cx, |contacts, cx| {
                    contacts.set_viewer(self.viewer.clone(), cx)
                });
                self.subscriptions.push(cx.subscribe(
                    &contacts,
                    |this, _, event: &ContactsEvent, cx| match event {
                        ContactsEvent::Back => this.leave_overlay(cx),
                        ContactsEvent::OpenNote(id) => this.open_session(id.clone(), cx),
                        ContactsEvent::OpenSettings(page) => {
                            this.navigate(Navigate::Open(Route::settings(page), false), cx)
                        }
                    },
                ));
                self.contacts = Some(contacts.clone());
                contacts
            }
        };
        contacts.update(cx, |contacts, cx| {
            contacts.activate(cx);
            if selection.is_some() {
                contacts.select(selection, cx);
            }
        });
    }

    fn watch(&mut self, cx: &mut Context<Self>) {
        let reply = self.runtime.watch_library();
        let cancel = self.watch_cancel.clone();
        cx.spawn(async move |this, cx| {
            let watch = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let mut watch = match watch {
                Ok(watch) => watch,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.set_status(error.to_string(), cx);
                        this.reload(cx);
                    });
                    return;
                }
            };
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                watch.snapshots.borrow_and_update();
                let error = watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok());
                if this
                    .update(cx, |this, cx| {
                        if let Some(error) = error {
                            this.set_status(format!("Library watch failed: {error}"), cx);
                        } else {
                            this.reload(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if watch.terminal_error().is_some() {
                    break;
                }
                match select(
                    watch.snapshots.changed().boxed(),
                    cancel.cancelled().boxed(),
                )
                .await
                {
                    Either::Left((Ok(()), _)) => {}
                    _ => break,
                }
            }
            let _ = watch.unsubscribe().await;
        })
        .detach();
    }

    fn reload_events(&mut self, cx: &mut Context<Self>) {
        self.events_cancel.cancel();
        self.events_cancel = CancellationToken::new();
        self.events_loaded = Some(std::time::Instant::now());
        let today = self.library.read(cx).today();
        let reply = super::timeline::load_events(&self.runtime, self.events_cancel.clone(), today);
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(events) => this
                    .library
                    .update(cx, |library, cx| library.set_events(events, cx)),
                Err(desktop_runtime::ServiceError::Cancelled) => {}
                Err(error) => this.set_status(format!("Calendar events failed: {error}"), cx),
            });
        })
        .detach();
    }

    fn watch_events(&mut self, cx: &mut Context<Self>) {
        let today = self.library.read(cx).today();
        if let Some((previous, _)) = self.events_watch.take() {
            previous.cancel();
        }
        let cancel = self.watch_cancel.child_token();
        self.events_watch = Some((cancel.clone(), today));
        let reply = super::timeline::watch_events(&self.runtime, today);
        cx.spawn(async move |this, cx| {
            let mut watch = match reply {
                Ok(reply) => match reply.receive().await {
                    Ok(watch) => watch,
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| this.set_status(error.to_string(), cx));
                        return;
                    }
                },
                Err(error) => {
                    let _ = this.update(cx, |this, cx| this.set_status(error.to_string(), cx));
                    return;
                }
            };
            loop {
                watch.snapshots.borrow_and_update();
                if cancel.is_cancelled()
                    || this.update(cx, |this, cx| this.reload_events(cx)).is_err()
                    || watch.terminal_error().is_some()
                {
                    break;
                }
                match select(
                    watch.snapshots.changed().boxed(),
                    cancel.cancelled().boxed(),
                )
                .await
                {
                    Either::Left((Ok(()), _)) => {}
                    _ => break,
                }
            }
            let _ = watch.unsubscribe().await;
        })
        .detach();
    }

    fn follow_events_date(&mut self, cx: &mut Context<Self>) {
        let today = self.library.read(cx).today();
        if self
            .events_watch
            .as_ref()
            .is_some_and(|(_, date)| *date != today)
        {
            self.watch_events(cx);
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let cancel = self.watch_cancel.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(delay) = this.update(cx, |this, cx| {
                    this.follow_events_date(cx);
                    if this.events_loaded.is_some_and(|loaded| {
                        loaded.elapsed() > std::time::Duration::from_secs(1800)
                    }) {
                        this.reload_events(cx);
                    }
                    this.library.update(cx, |library, cx| library.tick(cx))
                }) else {
                    break;
                };
                match select(
                    cx.background_executor().timer(delay).boxed(),
                    cancel.cancelled().boxed(),
                )
                .await
                {
                    Either::Left(_) => {}
                    Either::Right(_) => break,
                }
            }
        })
        .detach();
    }

    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.ready {
            return;
        }
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        let generation = self.generation.advance();
        let reply = self
            .runtime
            .library(self.query.clone(), self.cancellation.clone());
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                match result {
                    Ok(page) => this.show_page(page, cx),
                    Err(error) => {
                        this.set_status(
                            format!("Library refresh failed: {error}. Previous notes retained."),
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn show_startup_list(&mut self, list: StartupNoteList, cx: &mut Context<Self>) {
        self.cancellation.cancel();
        self.cancellation = list.1;
        let generation = self.generation.advance();
        cx.spawn(async move |this, cx| {
            let result = list.0.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                match result {
                    Ok(Ok(page)) => this.show_page(page, cx),
                    _ => this.reload(cx),
                }
            });
        })
        .detach();
    }

    fn show_page(&mut self, page: LibraryPage, cx: &mut Context<Self>) {
        if self
            .page
            .as_ref()
            .is_some_and(|previous| same_page(previous, &page))
        {
            return;
        }
        crate::startup_timing::mark("library_loaded");
        let page = Arc::new(page);
        self.page = Some(page.clone());
        self.library
            .update(cx, |library, cx| library.set_page(page, cx));
        cx.notify();
    }

    pub fn create(&mut self, listen: bool, cx: &mut Context<Self>) {
        self.create_note(listen, None, "".into(), cx);
    }

    pub fn create_from_dock(&mut self, cx: &mut Context<Self>) {
        let policy = crate::meeting::automation::MeetingAutomation::global(cx)
            .map(|automation| automation.read(cx).prefs().detection())
            .filter(|policy| policy.enabled);
        let Some((policy, apps)) = policy.zip(crate::meeting::schedule::apps::installed(cx)) else {
            return self.create(false, cx);
        };
        let route = self.current_route();
        let on_mic = cx.background_spawn(async move { apps.mic_apps().await });
        self.dock_create = Some(cx.spawn(async move |this, cx| {
            let listen = match on_mic.await {
                Ok(apps) => apps.iter().any(|app| policy.tracks(&app.id)),
                Err(error) => {
                    tracing::warn!(%error, "failed to read microphone usage");
                    false
                }
            };
            this.update(cx, |this, cx| {
                if this.current_route() == route {
                    this.create(listen, cx);
                }
            })
            .ok();
        }));
    }

    pub fn create_meeting(&mut self, cx: &mut Context<Self>) -> oneshot::Receiver<SessionId> {
        let (created, answer) = oneshot::channel();
        self.create_note(true, Some(created), "".into(), cx);
        answer
    }

    fn create_note(
        &mut self,
        listen: bool,
        created: Option<oneshot::Sender<SessionId>>,
        folder: Arc<str>,
        cx: &mut Context<Self>,
    ) {
        if !self.ready {
            return;
        }
        self.dock_create = None;
        if !matches!(self.transit, Transit::Creating)
            && let Some(saved) = self.note.update(cx, |note, cx| note.save_title(cx))
        {
            let _resume = cx.spawn(async move |this, cx| {
                let saved = matches!(saved.await, Ok(Ok(())));
                let _ = this.update(cx, |this, cx| {
                    if let (Transit::NewNote { .. }, true) = (this.transit(Transit::Idle), saved) {
                        this.create_note(listen, created, folder, cx);
                    }
                });
            });
            self.transit(Transit::NewNote { _resume });
            cx.notify();
            return;
        }
        if !self.may_leave(Leave::Navigate, cx) {
            return;
        }
        let untitled = crate::i18n::t_resolved("Untitled Note", cx);
        let title = if untitled.locale == crate::i18n::SOURCE_LOCALE {
            "Untitled note"
        } else {
            untitled.text
        };
        let reply = self.runtime.create_note_in(title.into(), folder);
        self.transit(Transit::Creating);
        self.note.update(cx, |note, _| note.cancel_open());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match reply { Ok(reply) => reply.receive().await, Err(error) => Err(error) };
            let _ = this.update(cx, |this, cx| {
                this.transit(Transit::Idle);
                match result {
                    Ok(session) => {
                        crate::telemetry::track(
                            "note_created",
                            &[("has_event_id", serde_json::json!(false))],
                        );
                        if this.may_leave(Leave::Navigate, cx) {
                            let new_slot = this.navigation.current().is_none_or(|tab| tab.route != Route::Home);
                            this.transit(Transit::Open(Navigate::Open(Route::Session(session.summary.id.clone()), new_slot), listen.then(|| session.summary.id.clone())));
                            let _ = created.map(|created| created.send(session.summary.id.clone()));
                            this.note.update(cx, |note, cx| note.show(session, cx));
                        } else {
                            this.set_status("The new note was created and is available in the library. Save current edits before opening it.".into(), cx);
                        }
                    }
                    Err(error) => this.set_status(format!("Note not created: {error}"), cx),
                }
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn show_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_open {
            return;
        }
        self.return_focus = window.focused(cx);
        self.picker_open = true;
        let offset = gpui::px(if self.sidebar.expanded { 2. } else { 0. });
        let active = match self.current_route() {
            Route::Session(id) => Some(id),
            _ => None,
        };
        self.picker
            .update(cx, |picker, cx| picker.open(offset, active, window, cx));
        cx.notify();
    }

    pub(super) fn shortcuts(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_folder(cx) {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if self.confirm_delete.is_some() {
            if event.keystroke.key == "escape" {
                self.close_delete_confirmation(cx);
            }
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key == "tab"
            && !modifiers.control
            && !modifiers.platform
            && !modifiers.alt
            && !modifiers.function
            && !self.shows_star_prompt()
            && self.new_folder_focus.is_rendered(window)
        {
            if self.focus.is_focused(window) {
                self.new_folder_focus.focus(window, cx);
            } else if self.new_folder_focus.is_focused(window) {
                if modifiers.shift {
                    self.focus.focus(window, cx);
                } else {
                    window.focus_next(cx);
                }
            } else {
                return;
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if modifiers.alt
            && modifiers.secondary(cx)
            && matches!(event.keystroke.key.as_str(), "left" | "right")
        {
            if matches!(self.current_route(), Route::Session(_)) {
                let forward = event.keystroke.key == "right";
                self.note.update(cx, |note, cx| note.step_view(forward, cx));
                cx.stop_propagation();
            }
            return;
        }
        if matches!(self.current_route(), Route::Session(_))
            && self
                .note
                .update(cx, |note, cx| note.find_shortcut(event, window, cx))
        {
            cx.stop_propagation();
        }
    }

    pub(crate) fn dismiss_overlay(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !modifiers.secondary(cx)
            && !modifiers.alt
            && !modifiers.shift
        {
            if self.chat.read(cx).is_open() {
                self.chat
                    .update(cx, |chat, cx| chat.event(ChatEvent::Close, window, cx));
            } else {
                self.leave_overlay(cx);
            }
            cx.stop_propagation();
        }
    }

    fn leave_overlay(&mut self, cx: &mut Context<Self>) {
        let Some(current) = self.navigation.current() else {
            return;
        };
        if matches!(current.route, Route::Home | Route::Onboarding) {
            return;
        }
        if let Some((slot, route)) = &current.return_to {
            if *slot != current.slot
                && self
                    .navigation
                    .tabs
                    .iter()
                    .any(|tab| tab.slot == *slot && &tab.route == route)
            {
                self.navigate(Navigate::Select(*slot), cx);
                return;
            }
            if *slot == current.slot && current.can_back() {
                self.navigate(Navigate::History(false), cx);
                return;
            }
        }
        if let Some(home) = self
            .navigation
            .tabs
            .iter()
            .find(|tab| tab.route == Route::Home)
        {
            self.navigate(Navigate::Select(home.slot), cx);
        } else {
            self.navigate(Navigate::Open(Route::Home, false), cx);
        }
    }
}

impl Drop for WorkspaceView {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.watch_cancel.cancel();
        self.events_cancel.cancel();
        self.star_prompt.watch.cancel();
        self.subscriptions.clear();
    }
}

fn same_page(previous: &LibraryPage, page: &LibraryPage) -> bool {
    previous.offset == page.offset
        && previous.has_more == page.has_more
        && previous.items.len() == page.items.len()
        && previous.items.iter().zip(page.items.iter()).all(|(a, b)| {
            a.id == b.id
                && a.title == b.title
                && a.created_at == b.created_at
                && a.folder_path == b.folder_path
                && a.tag_line == b.tag_line
                && a.event_start == b.event_start
                && a.event_end == b.event_end
                && a.event_all_day == b.event_all_day
                && a.has_event == b.has_event
                && a.has_content == b.has_content
        })
}

#[cfg(test)]
mod tests {
    use desktop_runtime::SessionSummary;

    use super::*;

    #[test]
    fn a_note_whose_event_turns_all_day_is_a_changed_page() {
        let page = |event_all_day| LibraryPage {
            items: [SessionSummary {
                id: SessionId("note".into()),
                title: "Offsite".into(),
                updated_at: "2026-12-01T10:00:00Z".into(),
                created_at: "2026-12-01T10:00:00Z".into(),
                folder_path: "".into(),
                tag_line: "".into(),
                event_start: "2026-12-10T00:00:00Z".into(),
                event_end: "2026-12-11T00:00:00Z".into(),
                event_all_day,
                has_event: true,
                has_content: false,
            }]
            .into(),
            offset: 0,
            has_more: false,
        };
        assert!(!same_page(&page(false), &page(true)));
    }

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..2000 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out");
    }

    #[gpui::test]
    fn home_drops_an_event_deleted_after_the_timezone_moved_the_date_back(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        let cx = cx.add_empty_window();
        let lane = LaneContext {
            runtime: runtime.clone(),
        };
        let workspace =
            cx.update(|window, cx| cx.new(|cx| WorkspaceView::new(lane, ready, window, cx)));
        let set_timezone = |timezone: chrono_tz::Tz, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.set_timeline_clock(false, Some(timezone), cx)
            })
        };
        let home_is_empty = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| workspace.library.read(cx).is_empty())
        };
        let execute = |sql: String| {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql, Vec::new())
                            .await
                            .map_err(|error| {
                                desktop_runtime::ServiceError::Failed(error.to_string().into())
                            })
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        set_timezone(chrono_tz::Pacific::Kiritimati, cx);
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.events_loaded.is_some())
        });
        let today = chrono::Utc::now()
            .with_timezone(&chrono_tz::Pacific::Pago_Pago)
            .date_naive();
        execute(format!(
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day) VALUES ('offsite','Offsite','{today}','{}',1)",
            today + chrono::Days::new(1)
        ));
        set_timezone(chrono_tz::Pacific::Pago_Pago, cx);
        settle(cx, |cx| !home_is_empty(cx));
        execute("UPDATE events SET deleted_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id = 'offsite'".into());
        settle(cx, home_is_empty);
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    fn shortcut_workspace<'a>(
        cx: &'a mut gpui::TestAppContext,
        directory: &std::path::Path,
    ) -> (
        RuntimeHandle,
        Entity<WorkspaceView>,
        std::rc::Rc<std::cell::Cell<bool>>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.bind_keys(crate::native_events::workspace_bindings(cx)));
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.join("library.sqlite"),
        })
        .unwrap();
        let lane = LaneContext {
            runtime: runtime.clone(),
        };
        let (workspace, cx) =
            cx.add_window_view(|window, cx| WorkspaceView::new(lane, ready, window, cx));
        let started = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = started.clone();
        cx.update(|_, cx| {
            cx.subscribe(&workspace, move |_, event: &WorkspaceEvent, _| {
                if matches!(event, WorkspaceEvent::Meeting(MeetingIntent::Start { .. })) {
                    flag.set(true);
                }
            })
            .detach()
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.ready)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus.focus(window, cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        (runtime, workspace, started, cx)
    }

    #[gpui::test]
    fn explicit_sidebar_choices_survive_relaunch_and_the_first_folder(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        workspace.update(window, |view, cx| view.toggle_sidebar(cx));
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        settle(window, |cx| {
            workspace.read_with(cx, |view, _| view.sidebar_expanded())
        });
        workspace.update(window, |view, cx| view.toggle_sidebar(cx));
        block_on(
            crate::workspace::folders::create(&runtime, "Research".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let loaded =
            |view: &WorkspaceView, cx: &App| !view.folders.read(cx).library().paths.is_empty();
        settle(window, |cx| workspace.read_with(cx, loaded));
        assert!(!workspace.read_with(window, |view, _| view.sidebar_expanded()));
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        settle(window, |cx| workspace.read_with(cx, loaded));
        assert!(!workspace.read_with(window, |view, _| view.sidebar_expanded()));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn each_workspace_shortcut_runs_its_action(cx: &mut gpui::TestAppContext) {
        type Ran = fn(&WorkspaceView, bool, &App) -> bool;
        let rows: [(&str, Ran); 8] = [
            ("secondary-n", |workspace, _, _| {
                matches!(workspace.current_route(), Route::Session(_))
            }),
            ("secondary-shift-n", |_, started, _| started),
            ("secondary-k", |workspace, _, _| workspace.picker_open),
            ("secondary-j", |workspace, _, cx| {
                workspace.chat.read(cx).is_open()
            }),
            ("secondary-,", |workspace, _, _| {
                workspace.current_route() == Route::settings("app")
            }),
            ("secondary-\\", |workspace, _, _| {
                workspace.sidebar_expanded()
            }),
            ("secondary-[", |workspace, _, _| {
                workspace.current_route() == Route::settings("app")
            }),
            ("secondary-[ secondary-]", |workspace, _, _| {
                workspace.current_route() == Route::Templates
            }),
        ];
        for (keys, ran) in rows {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, started, cx) = shortcut_workspace(cx, directory.path());
            assert!(!workspace.read_with(cx, |workspace, _| workspace.sidebar_expanded()));
            assert_eq!(
                workspace.read_with(cx, |w, _| w.current_route()),
                Route::Home
            );
            if keys.starts_with("secondary-[") {
                workspace.update(cx, |workspace, cx| {
                    workspace.navigate(Navigate::Open(Route::settings("app"), false), cx);
                    workspace.navigate(Navigate::Open(Route::Templates, false), cx);
                });
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }
            for key in keys.split(' ') {
                cx.simulate_keystrokes(key);
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }
            crate::test_support::wait_until(cx.executor(), keys, || {
                workspace.read_with(cx, |workspace, cx| ran(workspace, started.get(), cx))
            });
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_new_meeting_answers_with_the_note_it_starts(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| open(cx).is_some());
        let titled = open(cx).unwrap();
        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| {
                note.edit_title_draft("Board offsite".into(), cx)
            })
        });
        let started = std::rc::Rc::new(std::cell::RefCell::new(None));
        let _started = cx.update(|_, cx| {
            let started = started.clone();
            cx.subscribe(&workspace, move |_, event: &WorkspaceEvent, _| {
                if let WorkspaceEvent::Meeting(MeetingIntent::Start { session_id }) = event {
                    started.replace(Some(session_id.clone()));
                }
            })
        });
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.note.read(cx).has_unsaved_title(cx)
        }));
        let mut answer = workspace.update(cx, |workspace, cx| workspace.create_meeting(cx));
        settle(cx, |_| started.borrow().is_some());
        let started = started.borrow().clone().unwrap();
        assert_ne!(started, titled);
        assert_eq!(answer.try_recv(), Ok(Some(started)));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn shortcuts_stay_off_under_the_delete_confirmation_and_an_input_block(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let picker_open =
            |cx: &mut gpui::VisualTestContext| workspace.read_with(cx, |w, _| w.picker_open);
        let press = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.simulate_keystrokes("secondary-k");
        };
        workspace.update(cx, |workspace, cx| {
            workspace.request_delete_selected(Arc::from([SessionId("note".into())]), cx)
        });
        press(cx);
        assert!(!picker_open(cx), "the delete confirmation keeps the keys");
        workspace.update(cx, |workspace, cx| workspace.close_delete_confirmation(cx));
        cx.update(|window, cx| {
            crate::ui::a11y::set_window_input_blocked(window.window_handle(), true, cx)
        });
        press(cx);
        assert!(!picker_open(cx), "an input block keeps the keys");
        cx.update(|window, cx| {
            crate::ui::a11y::set_window_input_blocked(window.window_handle(), false, cx)
        });
        press(cx);
        assert!(picker_open(cx));
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn an_event_open_that_finishes_after_the_user_moved_on_does_not_navigate(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO events(id,title,started_at,ended_at,is_all_day) VALUES ('standup','Standup','2026-12-01T10:00:00Z','2026-12-01T10:30:00Z',0)".into(),
                            Vec::new(),
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let chosen = block_on(runtime.create_note("Chosen".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        let (release, held) = oneshot::channel::<()>();
        let hold = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        workspace.update(cx, |workspace, cx| {
            workspace.handle_unlocked_note(&OpenNote::Event("standup".into()), cx);
            workspace.open_session(chosen.clone(), cx);
        });
        release.send(()).unwrap();
        block_on(hold.receive()).unwrap();
        drain(&runtime);
        let settled = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .library
                    .read(cx)
                    .opening
                    .is_none()
                    .then(|| workspace.visible_session(cx))
                    .flatten()
            })
        };
        settle(cx, |cx| settled(cx).is_some());
        assert_eq!(settled(cx), Some(chosen));
        block_on(runtime.shutdown()).unwrap();
    }

    fn run_sql(runtime: &RuntimeHandle, sql: impl Into<String>) {
        let sql = sql.into();
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql, Vec::new())
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn hold(runtime: &RuntimeHandle) -> impl FnOnce() {
        let (release, held) = oneshot::channel::<()>();
        let hold = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        move || {
            release.send(()).unwrap();
            futures::executor::block_on(hold.receive()).unwrap();
        }
    }

    fn drain(runtime: &RuntimeHandle) {
        futures::executor::block_on(runtime.submit(|_| async { Ok(()) }).unwrap().receive())
            .unwrap();
    }

    #[gpui::test]
    fn reopening_an_event_is_not_taken_over_by_the_reply_to_the_first_open(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        run_sql(
            &runtime,
            "INSERT INTO events(id,title,started_at,ended_at,is_all_day) VALUES ('standup','Standup','2026-12-01T10:00:00Z','2026-12-01T10:30:00Z',0)",
        );
        let chosen = block_on(runtime.create_note("Chosen".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        let opening = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.library.read(cx).opening.is_some()
            })
        };
        let release_first = hold(&runtime);
        workspace.update(cx, |workspace, cx| {
            workspace.handle_unlocked_note(&OpenNote::Event("standup".into()), cx);
            workspace.open_session(chosen.clone(), cx);
        });
        let first_replied = runtime.submit(|_| async { Ok(()) }).unwrap();
        let release_second = hold(&runtime);
        workspace.update(cx, |workspace, cx| {
            workspace.handle_unlocked_note(&OpenNote::Event("standup".into()), cx)
        });
        assert!(opening(cx), "the second open starts");
        release_first();
        block_on(first_replied.receive()).unwrap();
        cx.run_until_parked();
        let second_kept = opening(cx);
        release_second();
        settle(cx, |cx| {
            !opening(cx)
                && workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx).is_some())
        });
        let shown = workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx));
        block_on(runtime.shutdown()).unwrap();
        assert!(
            second_kept,
            "the reply to the first open must leave the second open in place"
        );
        assert_ne!(
            shown,
            Some(chosen),
            "the second open lands on the event note"
        );
    }

    #[gpui::test]
    fn an_event_open_that_fails_after_the_user_moved_on_stays_quiet(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let chosen = block_on(runtime.create_note("Chosen".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        cx.update(|_, cx| crate::application::toasts::install(cx));
        let failure = format!("Could not open event: {}", ServiceError::Conflict);
        let showing = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| crate::application::toasts::is_showing(&failure, cx))
        };
        let release = hold(&runtime);
        workspace.update(cx, |workspace, cx| {
            workspace.handle_unlocked_note(&OpenNote::Event("missing".into()), cx);
            workspace.open_session(chosen.clone(), cx);
        });
        release();
        drain(&runtime);
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx))
                == Some(chosen.clone())
        });
        let stale = showing(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.handle_unlocked_note(&OpenNote::Event("missing".into()), cx)
        });
        settle(cx, |cx| showing(cx));
        block_on(runtime.shutdown()).unwrap();
        assert!(
            !stale,
            "a failure for an open the user left must not be shown"
        );
    }

    #[gpui::test]
    fn a_refused_move_still_drops_the_new_meeting_waiting_on_the_title(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, started, cx) = shortcut_workspace(cx, directory.path());
        cx.update(|_, cx| crate::application::toasts::install(cx));
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| {
            open(cx).is_some() && workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        let titled = open(cx).unwrap();
        run_sql(
            &runtime,
            format!(
                "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                 VALUES ('generated-title', 'sessions', '{}', 'title', '\"Remote title\"')",
                titled.0
            ),
        );
        let note = workspace.read_with(cx, |workspace, _| workspace.note.clone());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.version_conflicts_len() == 1)
        });
        note.update(cx, |note, cx| {
            note.edit_title_draft("Board offsite".into(), cx)
        });
        let release = hold(&runtime);
        let mut answer = workspace.update(cx, |workspace, cx| workspace.create_meeting(cx));
        note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
        assert!(note.read_with(cx, |note, _| note.is_versions_busy()));
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        release();
        drain(&runtime);
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                matches!(workspace.transit, Transit::Idle) && !workspace.note.read(cx).is_busy()
            })
        });
        drain(&runtime);
        cx.run_until_parked();
        let route = workspace.read_with(cx, |workspace, _| workspace.current_route());
        let retried = cx.update(|_, cx| {
            crate::application::toasts::is_showing(
                "Save or restore unsaved edits before closing or changing tabs.",
                cx,
            )
        });
        let _ = futures::executor::block_on(runtime.shutdown());
        assert!(
            !retried,
            "the dropped new meeting must not be attempted later"
        );
        assert!(
            !started.get(),
            "an obsolete new meeting must not start recording"
        );
        assert_eq!(answer.try_recv(), Err(oneshot::Canceled));
        assert_eq!(route, Route::Session(titled));
    }

    #[gpui::test]
    fn a_move_while_a_note_is_created_keeps_the_title_draft_and_starts_nothing_stale(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| {
            open(cx).is_some() && workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        let titled = open(cx).unwrap();
        let started = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _started = cx.update(|_, cx| {
            let started = started.clone();
            cx.subscribe(&workspace, move |_, event: &WorkspaceEvent, _| {
                if let WorkspaceEvent::Meeting(MeetingIntent::Start { session_id }) = event {
                    started.borrow_mut().push(session_id.clone());
                }
            })
        });
        let note = workspace.read_with(cx, |workspace, _| workspace.note.clone());
        let release = hold(&runtime);
        let mut first = workspace.update(cx, |workspace, cx| workspace.create_meeting(cx));
        note.update(cx, |note, cx| {
            note.edit_title_draft("Drafted meanwhile".into(), cx)
        });
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        let mut second = workspace.update(cx, |workspace, cx| workspace.create_meeting(cx));
        release();
        drain(&runtime);
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                matches!(workspace.transit, Transit::Idle) && !workspace.note.read(cx).is_busy()
            })
        });
        drain(&runtime);
        cx.run_until_parked();
        let first = first.try_recv().ok().flatten();
        let kept = open(cx) == Some(titled.clone())
            && note.read_with(cx, |note, cx| note.has_unsaved_title(cx));
        let stored = futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT title FROM sessions WHERE id = ?".into(),
                            vec![serde_json::json!(titled.0)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let saved = stored[0]["title"] == "Drafted meanwhile";
        let started = started.borrow().clone();
        let _ = futures::executor::block_on(runtime.shutdown());
        assert_eq!(second.try_recv(), Err(oneshot::Canceled));
        assert!(
            started.iter().all(|id| Some(id) == first.as_ref()),
            "only the note the first request created may start recording"
        );
        assert!(
            kept || saved,
            "the title typed during creation must not be lost"
        );
    }

    #[gpui::test]
    fn a_folder_note_refused_while_creating_leaves_the_sidebar_alone_later(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let kept = block_on(runtime.create_note("Folder note".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        workspace.update(cx, |workspace, cx| {
            if workspace.sidebar_expanded() {
                workspace.toggle_sidebar(cx)
            }
        });
        run_sql(
            &runtime,
            "CREATE TRIGGER refuse_new_note BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
        );
        workspace.update(cx, |workspace, cx| {
            workspace.create(false, cx);
            workspace.open_folder_note(kept.clone(), cx);
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| {
                matches!(workspace.transit, Transit::Idle)
            })
        });
        workspace.update(cx, |workspace, cx| workspace.open_session(kept.clone(), cx));
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx))
                == Some(kept.clone())
        });
        let expanded = workspace.read_with(cx, |workspace, _| workspace.sidebar_expanded());
        block_on(runtime.shutdown()).unwrap();
        assert!(
            !expanded,
            "a folder note click that was refused must not expand the sidebar on a later open"
        );
    }

    type EditorRequest =
        std::rc::Rc<std::cell::RefCell<Option<(SessionId, desktop_runtime::DocumentSnapshot)>>>;

    fn editor_requests(
        workspace: &Entity<WorkspaceView>,
        cx: &mut gpui::VisualTestContext,
    ) -> (EditorRequest, gpui::Subscription) {
        let requested = EditorRequest::default();
        let subscription = cx.update(|_, cx| {
            let requested = requested.clone();
            cx.subscribe(workspace, move |_, event: &WorkspaceEvent, _| {
                if let WorkspaceEvent::OpenEditor {
                    session_id,
                    document,
                } = event
                {
                    requested.replace(Some((session_id.clone(), document.clone())));
                }
            })
        });
        (requested, subscription)
    }

    fn mount_memo(
        runtime: &RuntimeHandle,
        workspace: &Entity<WorkspaceView>,
        requested: &EditorRequest,
        cx: &mut gpui::VisualTestContext,
    ) -> (Entity<crate::editor::EditorPane>, gpui::Subscription) {
        settle(cx, |_| requested.borrow().is_some());
        let (session_id, document) = requested.take().unwrap();
        let memo = cx.update(|window, cx| {
            let return_focus = workspace.read(cx).focus.clone();
            let lane = LaneContext {
                runtime: runtime.clone(),
            };
            let init = crate::contracts::EditorInit {
                session_id: session_id.clone(),
                document,
                return_focus,
            };
            cx.new(|cx| crate::editor::EditorPane::new(lane, init, window, cx))
        });
        workspace.update(cx, |workspace, cx| {
            workspace.set_editor_content(&session_id, memo.clone().into(), cx)
        });
        settle(cx, |cx| memo.read_with(cx, |memo, _| memo.is_loaded()));
        let workspace = workspace.clone();
        let forwarding = cx.update(|_, cx| {
            cx.subscribe(&memo, move |memo, event: &EditorEvent, cx| {
                let (id, dirty) = match event {
                    EditorEvent::Dirty { session_id, dirty } => (session_id.clone(), *dirty),
                    EditorEvent::Saved(snapshot) => {
                        (snapshot.session_id.clone(), memo.read(cx).is_dirty())
                    }
                    EditorEvent::SaveFailed { session_id, .. } => (session_id.clone(), true),
                    _ => return,
                };
                workspace.update(cx, |workspace, cx| {
                    workspace.set_session_dirty(id, dirty, cx)
                });
            })
        });
        (memo, forwarding)
    }

    fn type_in(
        memo: &Entity<crate::editor::EditorPane>,
        text: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.update(|window, cx| {
            memo.update(cx, |memo, cx| {
                gpui::EntityInputHandler::replace_text_in_range(memo, None, text, window, cx)
            })
        });
    }

    #[gpui::test]
    fn a_refused_move_also_drops_the_move_waiting_on_the_memo(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let (requested, _requests) = editor_requests(&workspace, cx);
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| {
            open(cx).is_some() && workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        let titled = open(cx).unwrap();
        let (memo, _forwarding) = mount_memo(&runtime, &workspace, &requested, cx);
        run_sql(
            &runtime,
            format!(
                "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                 VALUES ('generated-title', 'sessions', '{}', 'title', '\"Remote title\"')",
                titled.0
            ),
        );
        let note = workspace.read_with(cx, |workspace, _| workspace.note.clone());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.version_conflicts_len() == 1)
        });
        let release = hold(&runtime);
        type_in(&memo, " kept", cx);
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Home, false, cx)
        });
        note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
        assert!(note.read_with(cx, |note, _| note.is_versions_busy()));
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        release();
        settle(cx, |cx| {
            !memo.read_with(cx, |memo, _| memo.is_dirty())
                && workspace.read_with(cx, |workspace, cx| {
                    matches!(workspace.transit, Transit::Idle)
                        && !workspace.note.read(cx).is_busy()
                        && workspace.dirty.is_empty()
                })
        });
        drain(&runtime);
        cx.run_until_parked();
        let route = workspace.read_with(cx, |workspace, _| workspace.current_route());
        let _ = futures::executor::block_on(runtime.shutdown());
        assert_eq!(
            route,
            Route::Session(titled),
            "a refused newer move must not leave the earlier move to finish later"
        );
    }

    #[gpui::test]
    fn a_folder_note_move_whose_memo_save_fails_leaves_the_sidebar_alone_later(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        const UNSAVED: &str = "Save or restore unsaved edits before closing or changing tabs.";
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        cx.update(|_, cx| crate::application::toasts::install(cx));
        let (requested, _requests) = editor_requests(&workspace, cx);
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| {
            workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        let kept = block_on(runtime.create_note("Folder note".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        workspace.update(cx, |workspace, cx| {
            if workspace.sidebar_expanded() {
                workspace.toggle_sidebar(cx)
            }
        });
        let (memo, _forwarding) = mount_memo(&runtime, &workspace, &requested, cx);
        for event in ["INSERT", "UPDATE"] {
            run_sql(
                &runtime,
                format!(
                    "CREATE TRIGGER refuse_memo_{event} BEFORE {event} ON session_documents
                     WHEN NEW.kind = 'note' BEGIN SELECT RAISE(ABORT, 'disk is full'); END"
                ),
            );
        }
        type_in(&memo, " unsaved", cx);
        workspace.update(cx, |workspace, cx| {
            workspace.open_folder_note(kept.clone(), cx)
        });
        settle(cx, |cx| {
            cx.update(|_, cx| crate::application::toasts::is_showing(UNSAVED, cx))
        });
        for event in ["INSERT", "UPDATE"] {
            run_sql(&runtime, format!("DROP TRIGGER refuse_memo_{event}"));
        }
        memo.update(cx, |memo, cx| memo.retry_save(cx));
        settle(cx, |cx| {
            !memo.read_with(cx, |memo, _| memo.is_dirty())
                && workspace.read_with(cx, |workspace, _| workspace.dirty.is_empty())
        });
        workspace.update(cx, |workspace, cx| workspace.open_session(kept.clone(), cx));
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx))
                == Some(kept.clone())
        });
        let expanded = workspace.read_with(cx, |workspace, _| workspace.sidebar_expanded());
        block_on(runtime.shutdown()).unwrap();
        assert!(
            !expanded,
            "a folder note move that failed must not expand the sidebar on a later open"
        );
    }

    #[gpui::test]
    fn a_folder_note_move_dropped_by_a_refused_move_leaves_the_sidebar_alone_later(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let (requested, _requests) = editor_requests(&workspace, cx);
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        settle(cx, |cx| {
            open(cx).is_some() && workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        let titled = open(cx).unwrap();
        let (memo, _forwarding) = mount_memo(&runtime, &workspace, &requested, cx);
        let kept = block_on(runtime.create_note("Folder note".into()).unwrap().receive())
            .unwrap()
            .summary
            .id;
        workspace.update(cx, |workspace, cx| {
            if workspace.sidebar_expanded() {
                workspace.toggle_sidebar(cx)
            }
        });
        run_sql(
            &runtime,
            format!(
                "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                 VALUES ('generated-title', 'sessions', '{}', 'title', '\"Remote title\"')",
                titled.0
            ),
        );
        let note = workspace.read_with(cx, |workspace, _| workspace.note.clone());
        settle(cx, |cx| {
            note.read_with(cx, |note, _| note.version_conflicts_len() == 1)
        });
        let release = hold(&runtime);
        type_in(&memo, " kept", cx);
        workspace.update(cx, |workspace, cx| {
            workspace.open_folder_note(kept.clone(), cx)
        });
        note.update(cx, |note, cx| note.keep_this_version_for_test(cx));
        assert!(note.read_with(cx, |note, _| note.is_versions_busy()));
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        release();
        settle(cx, |cx| {
            !memo.read_with(cx, |memo, _| memo.is_dirty())
                && workspace.read_with(cx, |workspace, cx| {
                    matches!(workspace.transit, Transit::Idle)
                        && !workspace.note.read(cx).is_busy()
                        && workspace.dirty.is_empty()
                })
        });
        workspace.update(cx, |workspace, cx| workspace.open_session(kept.clone(), cx));
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| workspace.visible_session(cx))
                == Some(kept.clone())
        });
        let expanded = workspace.read_with(cx, |workspace, _| workspace.sidebar_expanded());
        block_on(runtime.shutdown()).unwrap();
        assert!(
            !expanded,
            "a folder note move dropped by a refused move must not expand the sidebar later"
        );
    }

    #[gpui::test]
    fn each_leave_refuses_on_the_blockers_of_its_scope(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        const RECORDING: &str = "Stop recording and finish saving before closing the window.";
        const UNSAVED: &str = "Save or restore unsaved edits before closing or changing tabs.";
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let toasts = cx.update(|_, cx| crate::application::toasts::install(cx));
        let open = block_on(runtime.create_note("Guard".into()).unwrap().receive()).unwrap();
        let id = open.summary.id.clone();
        let other = SessionId("other".into());
        let session = id.0.clone();
        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
                             VALUES ('guard-summary', ?, 'summary', '', 'prosemirror_json', ?, 0)"
                                .into(),
                            vec![
                                serde_json::json!(session),
                                serde_json::json!(r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Details"}]}]}"#),
                            ],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        workspace.update(cx, |workspace, cx| workspace.open_session(id.clone(), cx));
        let summary = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.note.update(cx, |note, cx| {
                    note.open_summary_editor_for_test("guard-summary", window, cx)
                })
            })
        };
        settle(cx, |cx| summary(cx).is_some());
        let summary = summary(cx).unwrap();
        settle(cx, |cx| {
            summary.read_with(cx, |editor, _| editor.document_body().is_some())
        });
        let hold = || {
            let (release, held) = oneshot::channel::<()>();
            let reply = runtime
                .submit(move |_| async move {
                    let _ = held.await;
                    Ok(())
                })
                .unwrap();
            move || {
                release.send(()).unwrap();
                block_on(reply.receive()).unwrap();
            }
        };
        let windows = std::rc::Rc::new(std::cell::Cell::new(0));
        let _windows = cx.update(|_, cx| {
            let windows = windows.clone();
            cx.subscribe(&workspace, move |_, event: &WorkspaceAction, _| {
                if matches!(event, WorkspaceAction::OpenNoteWindow(_)) {
                    windows.set(windows.get() + 1);
                }
            })
        });
        let check = |row: &str,
                     mounted: Option<&SessionId>,
                     expected: [Option<&str>; 4],
                     cx: &mut gpui::VisualTestContext| {
            let outcomes = [0, 1, 2, 3].map(|scope| {
                let opened = windows.get();
                let allowed = workspace.update(cx, |workspace, cx| match scope {
                    0 => {
                        workspace.handle_unlocked_note(&OpenNote::Window(id.clone()), cx);
                        true
                    }
                    1 => workspace.can_close(cx),
                    2 => workspace.can_flush_drafts_to_close(mounted, cx),
                    _ => workspace.can_flush_to_close(mounted, cx),
                });
                cx.run_until_parked();
                let allowed = allowed && (scope != 0 || windows.get() > opened);
                let shown = [RECORDING, UNSAVED]
                    .into_iter()
                    .find(|message| toasts.read_with(cx, |toasts, _| toasts.showing(message)));
                cx.update(|_, cx| {
                    crate::application::toasts::dismiss(RECORDING, cx);
                    crate::application::toasts::dismiss(UNSAVED, cx);
                });
                assert_eq!(allowed, shown.is_none(), "{row}: scope {scope}");
                shown
            });
            assert_eq!(
                outcomes, expected,
                "{row}: navigate, close, flush drafts, quit"
            );
        };

        check("nothing unsaved", Some(&id), [None; 4], cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_recording(id.clone(), true, cx)
        });
        check(
            "recording",
            Some(&id),
            [None, Some(RECORDING), None, Some(RECORDING)],
            cx,
        );
        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(id.clone(), true, cx)
        });
        check(
            "recording before a memo draft",
            None,
            [
                Some(UNSAVED),
                Some(RECORDING),
                Some(UNSAVED),
                Some(RECORDING),
            ],
            cx,
        );
        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(id.clone(), false, cx);
            workspace.set_recording(id.clone(), false, cx);
        });

        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| {
                note.edit_title_draft("Guard draft".into(), cx)
            })
        });
        check("title draft", Some(&id), [Some(UNSAVED); 4], cx);
        workspace.update(cx, |workspace, cx| {
            workspace
                .note
                .update(cx, |note, cx| note.edit_title_draft("Guard".into(), cx))
        });
        check("title draft undone", Some(&id), [None; 4], cx);

        let release = hold();
        summary.update(cx, |editor, cx| {
            editor.replace_content(
                r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Edited"}]}]}"#,
                cx,
            )
        });
        assert!(summary.read_with(cx, |editor, _| editor.is_dirty()));
        check(
            "summary draft",
            Some(&id),
            [Some(UNSAVED), Some(UNSAVED), None, None],
            cx,
        );
        release();
        settle(cx, |cx| {
            !summary.read_with(cx, |editor, _| editor.is_dirty())
                && workspace.read_with(cx, |workspace, cx| {
                    let note = workspace.note.read(cx);
                    !note.is_busy() && !note.has_unsaved_title(cx)
                })
        });
        check("summary saved", Some(&id), [None; 4], cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(id.clone(), true, cx)
        });
        check(
            "memo draft in the mounted editor",
            Some(&id),
            [Some(UNSAVED), Some(UNSAVED), None, None],
            cx,
        );
        check(
            "memo draft in another editor",
            Some(&other),
            [Some(UNSAVED); 4],
            cx,
        );
        check(
            "memo draft with nothing mounted",
            None,
            [Some(UNSAVED); 4],
            cx,
        );
        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(id.clone(), false, cx)
        });

        let release = hold();
        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| {
                note.edit_title_draft("Guard renamed".into(), cx);
                note.rename(cx);
            })
        });
        assert!(workspace.read_with(cx, |workspace, cx| workspace.note.read(cx).is_busy()));
        check("title save in flight", Some(&id), [Some(UNSAVED); 4], cx);
        release();
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                let note = workspace.note.read(cx);
                !note.is_busy() && !note.has_unsaved_title(cx)
            })
        });
        check("title saved", Some(&id), [None; 4], cx);

        let release = hold();
        workspace.update(cx, |workspace, cx| workspace.create(false, cx));
        check("creating a note", Some(&id), [Some(UNSAVED); 4], cx);
        release();
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| {
                matches!(workspace.current_route(), Route::Session(created) if created != id)
            })
        });
        block_on(runtime.shutdown()).unwrap();
    }
}
