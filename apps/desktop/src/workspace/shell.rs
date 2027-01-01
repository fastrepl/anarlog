use std::{
    collections::{HashMap, HashSet},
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
    navigation::{Navigation, Route, SlotId},
    open_note::{NoteEvent, NoteView},
    picker::{NotePicker, PickerEvent},
    templates_view::{TemplatesEvent, TemplatesView},
};
use crate::{
    application::toasts,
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
    LibraryNotOpened,
}

pub(crate) const KEY_CONTEXT: &str = "Workspace";
const STORE_RETRY: std::time::Duration = std::time::Duration::from_secs(2);
pub(crate) const RECORDING_MISSED: &str = "Recording didn't start. The new note wasn't ready yet.";

pub(crate) fn library_not_opened(
    runtime: &RuntimeHandle,
    cx: &App,
) -> Option<(String, &'static str)> {
    let RuntimeState::Closed(Err(error)) = runtime.state().borrow().clone() else {
        return None;
    };
    let refusal = match &error {
        ServiceError::Unsupported(_) => Some("Anarlog can't open your notes yet"),
        ServiceError::Failed(message)
            if message.contains("created by a newer version of Anarlog") =>
        {
            Some("Anarlog needs an update")
        }
        ServiceError::Failed(message)
            if desktop_runtime::PROFILE_IN_USE
                .split_once('{')
                .is_some_and(|(start, _)| message.starts_with(start)) =>
        {
            Some("Another copy of Anarlog is using your notes. Close it, then open Anarlog again.")
        }
        _ => None,
    };
    if let Some(refusal) = refusal {
        return Some(crate::i18n::tf_resolved(refusal, &[], cx));
    }
    let (reason, _) = crate::i18n::action_error_or(
        &error,
        "Something went wrong. Restart Anarlog to try again.",
        cx,
    );
    Some(crate::i18n::tf_resolved(
        "Couldn't open your notes: {error}",
        &[("error", &reason)],
        cx,
    ))
}

pub(crate) fn shortcut_hint(action: &dyn gpui::Action, window: &Window) -> Option<String> {
    let mut context = gpui::KeyContext::default();
    context.add(KEY_CONTEXT);
    window
        .highest_precedence_binding_for_action_in_context(action, context)
        .and_then(|binding| crate::product::binding_label(&binding))
}

gpui::actions!(
    workspace,
    [OpenPicker, ToggleChat, ToggleSidebar, GoBack, GoForward,]
);

#[derive(Clone)]
pub(super) enum Navigate {
    Open(Route, bool),
    Select(SlotId),
    History(bool),
}

#[derive(Clone, Copy)]
enum Leave<'a> {
    Navigate,
    Switch(Option<&'a SessionId>),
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
    google_contacts_cleanup: Option<Task<()>>,
    pub(super) chat: Entity<ChatView>,
    pub(super) automations: Entity<AutomationsView>,
    pub(super) navigation: Navigation,
    pub(super) home_sidebar: bool,
    pub(super) page_sidebar: bool,
    pub(super) page_width: super::page_width::PageWidth,
    pub(super) query: LibraryQuery,
    pub(super) page: Option<Arc<LibraryPage>>,
    generation: Generation,
    cancellation: CancellationToken,
    watch_cancel: CancellationToken,
    events_cancel: CancellationToken,
    events_loaded: Option<std::time::Instant>,
    events_watch: Option<(CancellationToken, chrono::NaiveDate)>,
    creating: Option<SessionId>,
    ready: bool,
    pub(super) picker_open: bool,
    pub(super) sidebar_folders: super::sidebar::SidebarFolders,
    pub(super) new_folder_focus: FocusHandle,
    pub(super) sidebar_focus: FocusHandle,
    pub(super) return_focus: Option<FocusHandle>,
    pub(super) pending: Option<Navigate>,
    pub(super) pending_create: Option<(bool, Option<oneshot::Sender<SessionId>>, Arc<str>)>,
    pub(super) dirty: HashSet<SessionId>,
    pub(crate) saving: HashMap<SessionId, (Entity<crate::editor::EditorPane>, Vec<Subscription>)>,
    pub(super) recording: HashSet<SessionId>,
    viewer: Option<Arc<str>>,
    starting: Option<SessionId>,
    reload_waiting: bool,
    pub(super) route_content: Option<(Route, AnyView)>,
    pub(super) title_bar: Option<AnyView>,
    pub(super) native_startup: Option<Result<(), SharedString>>,
    pub(crate) startup_retry: FocusHandle,
    pub(crate) library_failure_focus: FocusHandle,
    pub(super) pin_persistence: bool,
    pub(super) deletions: Vec<super::undo_delete::Pending>,
    pub(super) abandoned: HashMap<SessionId, super::undo_delete::Abandoned>,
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
        upcoming_meetings_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.library.update(cx, |library, cx| {
            library.set_metadata(show_folder, show_tags, cx);
            library.set_meetings_only(upcoming_meetings_only, cx);
        });
    }

    pub fn set_note_full_width(&mut self, full_width: bool, cx: &mut Context<Self>) {
        self.note
            .update(cx, |note, cx| note.set_full_width(full_width, cx));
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

    fn watch_folders(&mut self, cx: &mut Context<Self>) {
        self.folders.update(cx, |folders, cx| folders.watch(cx));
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
                Err(error) => this.set_status(crate::i18n::service_error(&error, cx), cx),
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
            FoldersEvent::Back => this.leave_overlay(cx),
            FoldersEvent::SignIn => cx.emit(WorkspaceEvent::Product(ProductRoute::Account)),
            FoldersEvent::Navigate(route) => {
                this.navigate(Navigate::Open(route.clone(), false), cx)
            }
            FoldersEvent::OpenNote(id) => this.open_session(id.clone(), cx),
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
            EditorEvent::OpenLink(url) => {
                if let Some(address) = crate::editor::system_address(url) {
                    cx.open_url(&address)
                } else {
                    this.set_status(
                        crate::i18n::t_resolved(
                            "This link scheme is not supported by the native preview.",
                            cx,
                        ),
                        cx,
                    )
                }
            }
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
                if let Some(intent) = this.pending.take() {
                    this.apply_navigation(intent, cx);
                }
                this.reload(cx);
                this.picker.update(cx, |picker, cx| {
                    picker.remember(session.summary.id.clone(), cx)
                });
                cx.notify();
            }
            NoteEvent::TitleUpdated(_) => {
                this.reload(cx);
                if let Some(intent) = this.pending.take() {
                    this.navigate(intent, cx);
                }
                cx.notify();
            }
            NoteEvent::RenameFailed => this.pending = None,
            NoteEvent::Request(request) => this.handle_note(request, cx),
            NoteEvent::OpenTemplates => this.navigate(Navigate::Open(Route::Templates, false), cx),
            NoteEvent::Open(route) => this.open_route(route.clone(), true, cx),
            NoteEvent::OpenFloatingPanel => cx.emit(WorkspaceAction::OpenFloatingPanel),
            NoteEvent::OpenReview(id) => {
                this.navigate(Navigate::Open(Route::Edit(id.clone()), true), cx)
            }
            NoteEvent::Failed => {
                this.pending = None;
                this.set_status(
                    crate::i18n::t_resolved(
                        "Could not open the destination. The current tab is unchanged.",
                        cx,
                    ),
                    cx,
                );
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
                if let Some(timeline) = &timeline {
                    note.update(cx, |note, cx| {
                        note.set_full_width(timeline.note_full_width, cx)
                    });
                }
                library.update(cx, |library, cx| {
                    if let Some(timeline) = timeline {
                        library.set_clock(timeline.use_24_hour_time, timeline.timezone, cx);
                        library.set_metadata(timeline.show_folder, timeline.show_tags, cx);
                        library.set_meetings_only(timeline.upcoming_meetings_only, cx);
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
                Err(_) => crate::application::lock::library_failed(cx),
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
            google_contacts_cleanup: None,
            chat,
            automations,
            navigation,
            home_sidebar: false,
            page_sidebar: false,
            page_width: Default::default(),
            query: startup_query(),
            page: first_page,
            generation: Generation::default(),
            cancellation: CancellationToken::new(),
            watch_cancel: CancellationToken::new(),
            events_cancel: CancellationToken::new(),
            events_loaded: None,
            events_watch: None,
            creating: None,
            ready: false,
            picker_open: false,
            sidebar_folders: Default::default(),
            new_folder_focus: cx.focus_handle().tab_stop(true),
            sidebar_focus: cx.focus_handle(),
            return_focus: None,
            pending: None,
            pending_create: None,
            dirty: HashSet::new(),
            saving: HashMap::new(),
            recording: HashSet::new(),
            viewer: None,
            starting: None,
            reload_waiting: false,
            route_content: None,
            title_bar,
            native_startup: None,
            startup_retry: cx.focus_handle().tab_stop(true),
            library_failure_focus: cx.focus_handle(),
            pin_persistence: false,
            deletions: Vec::new(),
            abandoned: HashMap::new(),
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
                cx.observe_window_bounds(window, Self::window_bounds_changed),
            ],
        }
    }

    pub fn set_status(
        &mut self,
        message: impl Into<crate::application::toasts::Localized>,
        cx: &mut Context<Self>,
    ) {
        crate::application::toasts::localized_error(message, cx);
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
                if !self.may_leave(Leave::Navigate, cx) || self.library.read(cx).opening() {
                    return;
                }
                let reply =
                    super::calendar::open_event(&self.runtime, event.clone(), self.viewer.clone());
                self.library.update(cx, |library, cx| {
                    library.set_opening(Some(event.clone()), cx)
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = match reply {
                        Ok(reply) => reply.receive().await,
                        Err(error) => Err(error),
                    };
                    let _ = this.update(cx, |this, cx| {
                        this.library
                            .update(cx, |library, cx| library.set_opening(None, cx));
                        match result {
                            Ok(id) => this.open_session(id, cx),
                            Err(error) => this.set_status(
                                crate::i18n::tf_resolved(
                                    "Could not open event: {error}",
                                    &[("error", &crate::i18n::action_error(&error, cx).0)],
                                    cx,
                                ),
                                cx,
                            ),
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
                            this.set_status(
                                crate::i18n::tf_resolved(
                                    "Could not delete event: {error}",
                                    &[("error", &crate::i18n::action_error(&error, cx).0)],
                                    cx,
                                ),
                                cx,
                            );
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
                            this.set_status(
                                crate::i18n::tf_resolved(
                                    "Could not show note folder: {error}",
                                    &[("error", &crate::i18n::action_error(&error, cx).0)],
                                    cx,
                                ),
                                cx,
                            );
                        });
                    }
                })
                .detach();
            }
            OpenNote::Delete(ids) => {
                if self.any_session_versions_busy(ids, cx) {
                    self.set_status(
                        crate::i18n::t_resolved(
                            "Finish resolving or restoring this note before deleting it.",
                            cx,
                        ),
                        cx,
                    );
                    return;
                }
                self.delete_notes(ids, false, cx);
            }
            OpenNote::DeleteSelected(ids) => {
                if self.any_session_versions_busy(ids, cx) {
                    self.set_status(
                        crate::i18n::t_resolved(
                            "Finish resolving or restoring this note before deleting it.",
                            cx,
                        ),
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
            self.set_status(
                crate::i18n::t_resolved("Stop the recording before moving this note.", cx),
                cx,
            );
            return;
        }
        let saving = cx
            .try_global::<crate::meeting::MeetingServices>()
            .is_some_and(|services| ids.iter().any(|id| services.capture.is_active(id)));
        if saving {
            self.set_status(
                crate::i18n::t_resolved(
                    "Wait for the recording to finish saving before moving this note.",
                    cx,
                ),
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
                    Err(error) => this.set_status(
                        crate::i18n::tf_resolved(
                            "Could not move the note: {error}",
                            &[("error", &crate::i18n::action_error(&error, cx).0)],
                            cx,
                        ),
                        cx,
                    ),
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

    pub fn takes_summary_edit(&self, session: &str, cx: &App) -> bool {
        self.visible_session(cx)
            .is_some_and(|visible| visible.0.as_ref() == session)
            && self.note.read(cx).takes_summary_edit(session, cx)
    }

    #[cfg(test)]
    pub(crate) fn visited_routes(&self) -> Vec<Route> {
        self.navigation.visited()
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
        (self.pending.is_none()
            && self.creating.is_none()
            && self.pending_create.is_none()
            && !self.library.read(cx).opening()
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
        if dirty {
            self.dirty.insert(id);
        } else {
            self.dirty.remove(&id);
            self.saving.remove(&id);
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
        if let Some(account) = std::mem::replace(&mut self.viewer, viewer.clone()) {
            super::contacts::google::forget(&self.runtime, account, cx);
        }
        self.google_contacts_cleanup =
            super::contacts::google::clean_up(&self.runtime, viewer.clone(), cx);
        self.set_automation_client(None, cx);
        self.picker
            .update(cx, |picker, cx| picker.set_viewer(viewer.clone(), cx));
        self.calendar
            .update(cx, |calendar, _| calendar.viewer = viewer.clone());
        self.calendar_sidebar
            .update(cx, |sidebar, cx| sidebar.set_viewer(viewer.clone(), cx));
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

    pub(crate) fn pending_quit_error(&self, error: ServiceError, cx: &App) -> ServiceError {
        self.templates.read(cx).quit_error(error, cx)
    }

    pub fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        self.may_leave(Leave::Close, cx)
    }

    pub fn can_open_settings(&mut self, cx: &mut Context<Self>) -> bool {
        self.may_leave(Leave::Navigate, cx)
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
        let exempt = match leave {
            Leave::Navigate | Leave::Close => None,
            Leave::Switch(mounted) | Leave::Flush(mounted) | Leave::Quit(mounted) => Some(mounted),
        };
        if matches!(leave, Leave::Close | Leave::Quit(_)) && !self.recording.is_empty() {
            Some(LeaveBlocker::Recording)
        } else if self.creating.is_some()
            && (!matches!(leave, Leave::Navigate | Leave::Switch(_)) || !self.dirty.is_empty())
        {
            Some(LeaveBlocker::Creating)
        } else if note.is_busy() {
            Some(LeaveBlocker::NoteBusy)
        } else if note.has_unsaved_title(cx) {
            Some(LeaveBlocker::TitleDraft)
        } else if !matches!(leave, Leave::Flush(_) | Leave::Quit(_)) && note.has_unsaved_summary(cx)
        {
            Some(LeaveBlocker::SummaryDraft)
        } else if self.dirty.iter().any(|id| {
            exempt.is_none_or(|mounted| mounted != Some(id) && !self.saving.contains_key(id))
        }) {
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
        self.set_status(crate::i18n::t_resolved(status, cx), cx);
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
                self.pending = Some(Navigate::Select(active));
                self.note.update(cx, |note, cx| note.open(id, cx));
            }
            _ => self.sync_route(cx),
        }
        cx.notify();
    }

    pub(super) fn navigate(&mut self, intent: Navigate, cx: &mut Context<Self>) {
        if matches!(self.pending_create.take(), Some((true, ..))) && self.can_record(cx) {
            self.recording_missed(RECORDING_MISSED, cx);
        }
        if self.note.read(cx).is_versions_busy() {
            self.set_status(
                crate::i18n::t_resolved(
                    "Finish resolving or restoring this note before changing tabs.",
                    cx,
                ),
                cx,
            );
            return;
        }
        if self.note.read(cx).has_unsaved_title(cx) {
            self.pending = Some(intent);
            cx.notify();
            self.note.update(cx, |note, cx| note.rename(cx));
            return;
        }
        let mounted = self.note.read(cx).dirty_memo(cx).map(|(id, _)| id);
        if !self.may_leave(Leave::Switch(mounted.as_ref()), cx) {
            return;
        }
        let Some(route) = self.destination(&intent) else {
            return;
        };
        self.note.update(cx, |note, _| note.cancel_open());
        if matches!(&route, Route::Session(_))
            && self
                .navigation
                .current()
                .is_some_and(|tab| tab.route == route)
        {
            self.pending = None;
            self.apply_navigation(intent, cx);
            return;
        }
        if let Route::Session(id) = &route {
            self.pending = Some(intent);
            if matches!(self.current_route(), Route::Session(_)) {
                cx.notify();
            }
            self.note.update(cx, |note, cx| note.open(id.clone(), cx));
        } else {
            self.pending = None;
            self.apply_navigation(intent, cx);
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
        self.page_sidebar = false;
        self.folders
            .update(cx, |folders, cx| folders.close_folder_menu(cx));
        cx.emit(WorkspaceAction::SidebarChanged);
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
        if !matches!(route, Route::Session(_)) {
            self.note.update(cx, |note, _| note.drop_meeting_info());
        }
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
        self.reload_held(cx);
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
                        ContactsEvent::GoogleImported => {
                            this.google_contacts_cleanup = super::contacts::google::clean_up(
                                &this.runtime,
                                this.viewer.clone(),
                                cx,
                            );
                        }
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
                        this.report_load_failure("Library", &error, cx);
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
                    .update(cx, |this, cx| match error {
                        Some(error) => this.report_load_failure("Library", &error, cx),
                        None => this.reload(cx),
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

    fn report_load_failure(
        &mut self,
        source: &'static str,
        error: &ServiceError,
        cx: &mut Context<Self>,
    ) {
        tracing::debug!(%error, source, "workspace data could not be loaded");
        let problem = crate::i18n::t_resolved("Something went wrong", cx);
        let text = format!("{} · {}", crate::i18n::t(source, cx), problem.text);
        self.set_status((text, problem.locale), cx);
    }

    fn reload_events(&mut self, cx: &mut Context<Self>) -> Task<bool> {
        let cancel = CancellationToken::new();
        let today = self.library.read(cx).today();
        let reply = super::timeline::load_events(&self.runtime, cancel.clone(), today);
        if matches!(reply, Err(ServiceError::Busy)) {
            return Task::ready(false);
        }
        std::mem::replace(&mut self.events_cancel, cancel).cancel();
        self.events_loaded = Some(std::time::Instant::now());
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(events) => this
                    .library
                    .update(cx, |library, cx| library.set_events(events, cx)),
                Err(ServiceError::Cancelled | ServiceError::Closed) => {}
                Err(error) => this.report_load_failure("Calendar", &error, cx),
            });
            true
        })
    }

    fn watch_events(&mut self, cx: &mut Context<Self>) {
        let today = self.library.read(cx).today();
        if let Some((previous, _)) = self.events_watch.take() {
            previous.cancel();
        }
        let cancel = self.watch_cancel.child_token();
        self.events_watch = Some((cancel.clone(), today));
        let runtime = self.runtime.clone();
        let reply = super::timeline::watch_events(&runtime);
        cx.spawn(async move |this, cx| {
            let watch = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let mut watch = match watch {
                Ok(watch) => watch,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.report_load_failure("Calendar", &error, cx)
                    });
                    return;
                }
            };
            loop {
                watch.snapshots.borrow_and_update();
                if cancel.is_cancelled() {
                    break;
                }
                let Ok(reload) = this.update(cx, |this, cx| this.reload_events(cx)) else {
                    break;
                };
                if !reload.await
                    && matches!(
                        cancel.run_until_cancelled(runtime.queue_space()).await,
                        Some(Ok(()))
                    )
                {
                    continue;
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
                        this.reload_events(cx).detach();
                    }
                    this.note.update(cx, |note, cx| note.follow_day(cx));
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
        if self.starting.is_some() && matches!(self.current_route(), Route::Session(_)) {
            self.reload_waiting = true;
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
                        if this.page.is_some() {
                            tracing::debug!(%error, "notes list could not be refreshed");
                            this.set_status(
                                crate::i18n::t_resolved(
                                    "Couldn't refresh the notes list. It may be out of date.",
                                    cx,
                                ),
                                cx,
                            );
                        } else {
                            this.report_load_failure("Library", &error, cx);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn show_startup_list(&mut self, list: StartupNoteList, cx: &mut Context<Self>) {
        self.cancellation.cancel();
        let StartupNoteList(page, cancellation, mut timeline) = list;
        self.cancellation = cancellation;
        let generation = self.generation.advance();
        cx.spawn(async move |this, cx| {
            let result = page.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                if let Ok(Some(timeline)) = timeline.try_recv() {
                    this.set_note_full_width(timeline.note_full_width, cx);
                    this.library.update(cx, |library, cx| {
                        library.set_clock(timeline.use_24_hour_time, timeline.timezone, cx);
                        library.set_metadata(timeline.show_folder, timeline.show_tags, cx);
                        library.set_meetings_only(timeline.upcoming_meetings_only, cx);
                    });
                }
                match result {
                    Ok(Ok(page)) => this.show_page(page, cx),
                    _ => this.reload(cx),
                }
            });
        })
        .detach();
    }

    pub(super) fn show_page(&mut self, mut page: LibraryPage, cx: &mut Context<Self>) {
        if !self.deletions.is_empty() {
            page.items = page
                .items
                .iter()
                .filter(|item| !self.undo_offered(&item.id))
                .cloned()
                .collect();
        }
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

    pub(crate) fn library_failure(&self, cx: &App) -> Option<(String, &'static str)> {
        if self.ready {
            return None;
        }
        library_not_opened(&self.runtime, cx)
    }

    pub fn new_recording(&mut self, cx: &mut Context<Self>) {
        if self.library_failure(cx).is_some() {
            cx.emit(WorkspaceAction::LibraryNotOpened);
            return;
        }
        self.create_note(true, None, "".into(), cx);
    }

    pub fn create_meeting(&mut self, cx: &mut Context<Self>) -> oneshot::Receiver<SessionId> {
        let (created, answer) = oneshot::channel();
        self.create_note(true, Some(created), "".into(), cx);
        answer
    }

    fn can_record(&self, cx: &App) -> bool {
        crate::meeting::live::LiveState::recording(cx)
            .is_none_or(|recording| self.undo_offered(&recording))
    }

    pub(crate) fn is_creating(&self) -> bool {
        self.creating.is_some() || self.starting.is_some() || self.pending_create.is_some()
    }

    pub(crate) fn create_note(
        &mut self,
        listen: bool,
        created: Option<oneshot::Sender<SessionId>>,
        folder: Arc<str>,
        cx: &mut Context<Self>,
    ) {
        if !self.ready || self.is_creating() {
            return;
        }
        if let Some(saved) = self.note.update(cx, |note, cx| note.save_title(cx)) {
            self.pending = None;
            self.pending_create = Some((listen, created, folder));
            cx.notify();
            cx.spawn(async move |this, cx| {
                let saved = saved.await;
                let _ = this.update(cx, |this, cx| {
                    let Some((listen, created, folder)) = this.pending_create.take() else {
                        return;
                    };
                    match saved {
                        Ok(Ok(())) => this.create_note(listen, created, folder, cx),
                        Ok(Err(error))
                            if listen
                                && !matches!(error, ServiceError::Cancelled)
                                && this.can_record(cx) =>
                        {
                            this.recording_missed(RECORDING_MISSED, cx)
                        }
                        _ => {}
                    }
                });
            })
            .detach();
            return;
        }
        let mounted = self.note.read(cx).dirty_memo(cx).map(|(id, _)| id);
        if !self.may_leave(Leave::Switch(mounted.as_ref()), cx) {
            return;
        }
        let untitled = crate::i18n::t_resolved("Untitled Note", cx);
        let title = if untitled.locale == crate::i18n::SOURCE_LOCALE {
            "Untitled note"
        } else {
            untitled.text
        };
        let session = desktop_runtime::OpenSession::unstored(title.into(), folder);
        let stored = match self.runtime.store_note(session.clone()) {
            Ok(stored) => stored,
            Err(error) => return self.note_not_created(&error, false, cx),
        };
        let id = session.summary.id.clone();
        self.creating = Some(id.clone());
        if listen && self.can_record(cx) {
            self.starting = Some(id.clone());
            toasts::dismiss(RECORDING_MISSED, cx);
        }
        let new_slot = self
            .navigation
            .current()
            .is_none_or(|tab| tab.route != Route::Home);
        self.pending = Some(Navigate::Open(Route::Session(id.clone()), new_slot));
        self.note.update(cx, |note, cx| {
            note.show(session.clone(), cx);
            note.set_starting(self.starting.is_some(), cx);
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = stored.receive().await;
            let stored = result.is_ok();
            let _ = this.update(cx, |this, cx| {
                this.creating.take_if(|creating| *creating == id);
                match result {
                    Ok(()) => this.note_stored(id.clone(), created, cx),
                    Err(error) => {
                        this.start_answered(&id, cx);
                        let kept = this.has_draft(&id, cx);
                        if !kept {
                            this.forget_sessions(&Arc::from([id.clone()]), cx);
                        }
                        this.note_not_created(&error, kept, cx);
                    }
                }
                cx.notify();
            });
            if stored {
                return;
            }
            loop {
                cx.background_executor().timer(STORE_RETRY).await;
                let retry = this.update(cx, |this, cx| {
                    let draft = this.has_draft(&id, cx);
                    (draft || this.current_route() == Route::Session(id.clone()))
                        .then(|| draft.then(|| this.runtime.store_note(session.clone())))
                });
                let Ok(Some(retry)) = retry else {
                    return;
                };
                if let Some(Ok(retry)) = retry
                    && retry.receive().await.is_ok()
                {
                    break;
                }
            }
            while let Ok(true) = this.update(cx, |this, cx| {
                this.note
                    .update(cx, |note, cx| note.resend_first_title(&id, cx))
            }) {
                cx.background_executor().timer(STORE_RETRY).await;
            }
        })
        .detach();
    }

    fn has_draft(&self, id: &SessionId, cx: &App) -> bool {
        let note = self.note.read(cx);
        self.dirty.contains(id)
            || self.saving.contains_key(id)
            || note.session_id() == Some(id)
                && (note.has_unsaved_title(cx) || note.dirty_memo(cx).is_some())
    }

    fn note_stored(
        &mut self,
        id: SessionId,
        created: Option<oneshot::Sender<SessionId>>,
        cx: &mut Context<Self>,
    ) {
        self.note.update(cx, |note, _| note.set_stored(&id));
        crate::telemetry::track(
            "note_created",
            &[("has_event_id", serde_json::json!(false))],
        );
        if self.visible_session(cx).as_ref() != Some(&id) {
            if self.starting.as_ref() == Some(&id) {
                self.recording_missed(RECORDING_MISSED, cx);
            }
            self.start_answered(&id, cx);
            return;
        }
        if let Some(created) = created {
            let _ = created.send(id.clone());
        }
        if self.starting.is_some() {
            cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Start {
                session_id: id,
            }));
        }
    }

    fn note_not_created(
        &mut self,
        error: &desktop_runtime::ServiceError,
        kept: bool,
        cx: &mut Context<Self>,
    ) {
        let reason = if kept {
            crate::i18n::unsaved_text_error(error, cx).0
        } else {
            crate::i18n::action_error(error, cx).0
        };
        self.set_status(
            crate::i18n::tf_resolved("Note not created: {error}", &[("error", &reason)], cx),
            cx,
        );
    }

    pub(crate) fn recording_missed(&mut self, message: &'static str, cx: &mut Context<Self>) {
        let message = crate::i18n::t_resolved(message, cx);
        toasts::show(
            toasts::Toast::error(message.text)
                .locale(message.locale)
                .id(RECORDING_MISSED),
            cx,
        );
    }

    pub fn start_answered(&mut self, id: &SessionId, cx: &mut Context<Self>) {
        if self.starting.take_if(|starting| starting == id).is_none() {
            return;
        }
        self.note
            .update(cx, |note, cx| note.set_starting(false, cx));
        self.reload_held(cx);
    }

    pub(super) fn cancel_start(&mut self, ids: &[SessionId], cx: &mut Context<Self>) {
        self.creating.take_if(|creating| ids.contains(creating));
        if let Some(id) = self.starting.clone().filter(|id| ids.contains(id)) {
            self.start_answered(&id, cx);
        }
    }

    pub(crate) fn cancel_unsent_start(&mut self, cx: &mut Context<Self>) -> bool {
        let can_record = self.can_record(cx);
        if let Some((listen, ..)) = &mut self.pending_create {
            return std::mem::take(listen) && can_record;
        }
        let Some(id) = self.starting.clone().filter(|_| self.creating.is_some()) else {
            return false;
        };
        self.start_answered(&id, cx);
        true
    }

    fn reload_held(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.reload_waiting) {
            self.reload(cx);
        }
    }

    pub(super) fn show_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_open {
            return;
        }
        self.return_focus = window.focused(cx);
        self.picker_open = true;
        let offset = gpui::px(if self.sidebar_expanded() { 2. } else { 0. });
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
            && self.step_tab(modifiers.shift, window, cx)
        {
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
            cx.stop_propagation();
            if self
                .note
                .update(cx, |note, cx| note.dismiss_live_transcript(cx))
                || self
                    .folders
                    .update(cx, |folders, cx| folders.close_folder_menu(cx))
                || (self.current_route() == Route::Templates
                    && self
                        .templates
                        .update(cx, |templates, cx| templates.dismiss_overlay(window, cx)))
            {
                return;
            }
            if self.chat.read(cx).is_open() {
                self.chat
                    .update(cx, |chat, cx| chat.event(ChatEvent::Close, window, cx));
            } else {
                self.leave_overlay(cx);
            }
        }
    }

    pub(super) fn calendar_covered(&self, window: &Window, cx: &gpui::App) -> bool {
        self.calendar_sidebar.read(cx).covers_page() || self.page_covered(window, cx)
    }

    pub(super) fn page_covered(&self, window: &Window, cx: &gpui::App) -> bool {
        !crate::chat::dock_shown(&self.chat, window, cx)
            || crate::product::cloud::device_approval_view::is_open(cx)
    }

    pub(super) fn tab_into_list(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) && !self.calendar.read(cx).contains_focused(window, cx) {
            return;
        }
        match self.current_route() {
            Route::Calendar if !self.calendar_covered(window, cx) => self
                .calendar
                .update(cx, |calendar, cx| calendar.tab(event, window, cx)),
            Route::Templates => self
                .templates
                .update(cx, |templates, cx| templates.tab(event, window, cx)),
            Route::Folders | Route::Folder(_) => self
                .folders
                .update(cx, |folders, cx| folders.tab(event, window, cx)),
            Route::Automations => self
                .automations
                .update(cx, |automations, cx| automations.tab(event, window, cx)),
            _ => {}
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
                && a.event_color == b.event_color
                && a.has_event == b.has_event
                && a.has_content == b.has_content
                && a.meeting_kind == b.meeting_kind
        })
}

#[cfg(test)]
pub(super) mod tests {
    use desktop_runtime::SessionSummary;

    use super::*;

    #[test]
    fn a_note_whose_event_turns_all_day_or_meeting_kind_changes_is_a_changed_page() {
        let page = |event_all_day, meeting_kind| LibraryPage {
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
                event_color: "".into(),
                has_event: true,
                has_content: false,
                meeting_kind,
            }]
            .into(),
            offset: 0,
            has_more: false,
        };
        let kind = Some(desktop_runtime::MeetingKind::Interview);
        assert!(!same_page(&page(false, None), &page(true, None)));
        assert!(!same_page(&page(false, None), &page(false, kind)));
    }

    pub(in crate::workspace) fn settle(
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
            r#"INSERT INTO events(id,title,started_at,ended_at,is_all_day,participants_json) VALUES ('offsite','Offsite','{today}','{}',1,'[{{"email":"team@example.com"}}]')"#,
            today + chrono::Days::new(1)
        ));
        set_timezone(chrono_tz::Pacific::Pago_Pago, cx);
        settle(cx, |cx| !home_is_empty(cx));
        execute("UPDATE events SET deleted_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id = 'offsite'".into());
        settle(cx, home_is_empty);
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    pub(in crate::workspace) fn shortcut_workspace<'a>(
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
            workspace.read_with(cx, |workspace, _| {
                workspace.ready && workspace.page.is_some()
            })
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus.focus(window, cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        (runtime, workspace, started, cx)
    }

    #[gpui::test]
    fn imported_google_contacts_outlast_startup_and_leave_on_sign_out(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        use futures::executor::block_on;

        use crate::{product::integrations::fake::FakeIntegrations, test_support::run_queued};

        let fake = Arc::new(FakeIntegrations::default());
        *fake.connections_error.lock().unwrap() =
            Some(desktop_runtime::ServiceError::Failed("offline".into()));
        cx.update(|cx| {
            cx.set_global(crate::product::integrations::Installed(fake.clone()));
        });
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let set_viewer = |account: Option<&str>, window: &mut gpui::VisualTestContext| {
            let account: Option<Arc<str>> = account.map(Arc::from);
            fake.sign_in(account.clone());
            workspace.update(window, |view, cx| view.set_viewer(account, cx));
            run_queued(window.executor(), &runtime);
        };
        let checks = || fake.connection_checks.load(Ordering::SeqCst);

        set_viewer(Some("account-a"), window);
        let idle = checks();
        window
            .executor()
            .advance_clock(std::time::Duration::from_secs(24 * 60 * 60));
        run_queued(window.executor(), &runtime);
        assert_eq!((idle, checks()), (0, 0));
        set_viewer(None, window);

        block_on(
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO local_google_contact_sources (account_id, connection_id, import_id)
                           VALUES ('account-a', 'contacts-1', 'import');
                         INSERT INTO local_google_contacts (id, account_id, name)
                           VALUES ('1', 'account-a', 'Ada');
                         INSERT INTO humans (id, name) VALUES ('grace', 'Grace');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let count = |table: &str| {
            block_on(
                runtime
                    .read_rows(format!("SELECT COUNT(*) AS n FROM {table}"), vec![])
                    .unwrap()
                    .receive(),
            )
            .unwrap()[0]["n"]
                .as_i64()
                .unwrap()
        };

        set_viewer(None, window);
        assert_eq!(count("local_google_contacts"), 1);
        set_viewer(Some("account-a"), window);
        assert!(checks() > 0);
        assert_eq!(count("local_google_contacts"), 1);
        let (release, held) = futures::channel::oneshot::channel::<()>();
        drop(
            runtime
                .submit(move |_| async move {
                    let _ = held.await;
                    Ok(())
                })
                .unwrap(),
        );
        for account in [None, Some("account-a")] {
            let account: Option<Arc<str>> = account.map(Arc::from);
            fake.sign_in(account.clone());
            workspace.update(window, |view, cx| view.set_viewer(account, cx));
        }
        release.send(()).unwrap();
        run_queued(window.executor(), &runtime);
        assert_eq!(count("local_google_contacts"), 0);
        assert_eq!(count("humans WHERE id = 'grace'"), 1);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_first_google_import_is_checked_hourly_after_contacts_closes(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{sync::atomic::Ordering, time::Duration};

        use futures::executor::block_on;

        use crate::{
            product::integrations::{Installed, fake::FakeIntegrations},
            test_support::run_queued,
        };

        let fake = Arc::new(FakeIntegrations::default());
        fake.sign_in(Some("account-a".into()));
        fake.on_connect
            .lock()
            .unwrap()
            .push(FakeIntegrations::connection(
                "google-contacts",
                "contacts-1",
                None,
            ));
        fake.responses.lock().unwrap().push((
            "/nango/google-contacts/list".into(),
            Ok(
                serde_json::json!({"contacts": [{"resource_name": "people/1", "name": "Ada",
                "emails": [], "organization": null, "job_title": null, "photo_url": null}],
                "next_page_token": null}),
            ),
        ));
        cx.update(|cx| cx.set_global(Installed(fake.clone())));
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let settled = |window: &mut gpui::VisualTestContext| {
            run_queued(window.executor(), &runtime);
            window.update(|window, cx| window.draw(cx).clear(cx));
        };
        let hour = |window: &mut gpui::VisualTestContext| {
            window
                .executor()
                .advance_clock(Duration::from_secs(60 * 60));
            settled(window);
        };
        let checks = || fake.connection_checks.load(Ordering::SeqCst);
        let stored = || {
            block_on(
                runtime
                    .read_rows("SELECT id FROM local_google_contacts".into(), vec![])
                    .unwrap()
                    .receive(),
            )
            .unwrap()
            .len()
        };
        let open = |route: Route, window: &mut gpui::VisualTestContext| {
            workspace.update(window, |view, cx| {
                view.navigate(Navigate::Open(route, false), cx)
            });
            settled(window);
        };

        workspace.update(window, |view, cx| {
            view.set_viewer(Some("account-a".into()), cx)
        });
        settled(window);
        hour(window);
        assert_eq!(checks(), 0);

        open(Route::Contacts, window);
        let button = window.debug_bounds("google-contacts-import").unwrap();
        window.simulate_click(button.center(), gpui::Modifiers::default());
        settled(window);
        assert_eq!((fake.opened.lock().unwrap().len(), stored()), (1, 1));

        open(Route::Templates, window);
        let before = checks();
        hour(window);
        assert_eq!((checks(), stored()), (before + 1, 1));
        fake.connections.lock().unwrap().clear();
        hour(window);
        assert_eq!((checks(), stored()), (before + 2, 0));
        hour(window);
        assert_eq!(checks(), before + 2);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_folder_sidebar_opens_only_on_request(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        workspace.update(window, |view, cx| view.toggle_sidebar(cx));
        assert!(workspace.read_with(window, |view, _| view.sidebar_expanded()));
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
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
    }

    #[gpui::test]
    fn each_workspace_shortcut_runs_its_action(cx: &mut gpui::TestAppContext) {
        type Ran = fn(&WorkspaceView, bool, &App) -> bool;
        let rows: [(&str, Ran); 7] = [
            ("secondary-n", |workspace, started, _| {
                started && matches!(workspace.current_route(), Route::Session(_))
            }),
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
        workspace.update(cx, |workspace, cx| {
            workspace.create_note(false, None, "".into(), cx)
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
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
        workspace.update(cx, |workspace, cx| {
            workspace.create_note(false, None, "".into(), cx)
        });
        check(
            "creating a note",
            Some(&id),
            [None, Some(UNSAVED), Some(UNSAVED), Some(UNSAVED)],
            cx,
        );
        release();
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| {
                matches!(workspace.current_route(), Route::Session(created) if created != id)
            })
        });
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

    fn stored_title(runtime: &RuntimeHandle, id: &SessionId) -> String {
        stored_titles(runtime, id).remove(0)
    }

    fn stored_titles(runtime: &RuntimeHandle, id: &SessionId) -> Vec<String> {
        let id = id.0.clone();
        let rows = futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT title FROM sessions WHERE id = ?".into(),
                            vec![serde_json::json!(id)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        rows.iter()
            .map(|row| row["title"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn recordings_started(
        workspace: &Entity<WorkspaceView>,
        cx: &mut gpui::VisualTestContext,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Vec<SessionId>>>,
        Subscription,
    ) {
        let started = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let events = started.clone();
        let subscription = cx.update(|_, cx| {
            cx.subscribe(workspace, move |_, event: &WorkspaceEvent, _| {
                if let WorkspaceEvent::Meeting(MeetingIntent::Start { session_id }) = event {
                    events.borrow_mut().push(session_id.clone());
                }
            })
        });
        (started, subscription)
    }

    #[gpui::test]
    fn a_new_recording_opens_at_once_and_starts_when_its_note_is_stored(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let (started, _started) = recordings_started(&workspace, cx);
        let release = hold(&runtime);
        workspace.update(cx, |workspace, cx| workspace.new_recording(cx));
        let Route::Session(id) = workspace.read_with(cx, |w, _| w.current_route()) else {
            panic!("the note waits for the database");
        };
        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| {
                note.edit_title_draft("Typed early".into(), cx)
            });
            workspace.new_recording(cx);
        });
        cx.run_until_parked();
        assert_eq!(*started.borrow(), []);
        release();
        settle(cx, |_| !started.borrow().is_empty());
        assert_eq!(*started.borrow(), std::slice::from_ref(&id));
        workspace.update(cx, |workspace, cx| {
            workspace.note.update(cx, |note, cx| note.rename(cx))
        });
        settle(cx, |cx| {
            workspace.read_with(cx, |w, cx| !w.note.read(cx).has_unsaved_title(cx))
        });
        assert_eq!(stored_title(&runtime, &id), "Typed early");
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn a_new_recording_dropped_by_leaving_its_note_says_it_did_not_start(
        cx: &mut gpui::TestAppContext,
    ) {
        for (leave, says) in [
            ("home", true),
            ("while the last title saves", true),
            ("while the last title fails to save", true),
            ("delete", false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
            cx.update(|_, cx| toasts::install(cx));
            let (started, _started) = recordings_started(&workspace, cx);
            let refused = leave == "while the last title fails to save";
            let queued = refused || leave == "while the last title saves";
            if queued {
                workspace.update(cx, |workspace, cx| {
                    workspace.create_note(false, None, "".into(), cx)
                });
                settle(cx, |cx| {
                    workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.note.update(cx, |note, cx| {
                        note.edit_title_draft("Last meeting".into(), cx)
                    })
                });
                if refused {
                    run_sql(
                        &runtime,
                        "CREATE TRIGGER refuse_rename BEFORE UPDATE OF title ON sessions
                         BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
                    );
                }
            }
            let release = hold(&runtime);
            workspace.update(cx, |workspace, cx| {
                workspace.new_recording(cx);
                assert_eq!(workspace.pending_create.is_some(), queued);
            });
            workspace.update(cx, |workspace, cx| {
                let Route::Session(id) = workspace.current_route() else {
                    panic!("no note is open");
                };
                if leave == "delete" {
                    workspace.delete_notes(std::slice::from_ref(&id), false, cx);
                } else {
                    workspace.open_route(Route::Home, false, cx);
                }
            });
            release();
            drain(&runtime);
            settle(cx, |cx| {
                workspace.read_with(cx, |w, cx| {
                    !w.is_creating() && w.pending.is_none() && !w.note.read(cx).is_busy()
                })
            });
            assert_eq!(*started.borrow(), [], "{leave}");
            assert_eq!(
                workspace.read_with(cx, |w, _| w.current_route()) == Route::Home,
                !refused,
                "{leave}"
            );
            assert_eq!(
                cx.update(|_, cx| toasts::is_showing(RECORDING_MISSED, cx)),
                says,
                "{leave}"
            );
            if refused {
                run_sql(&runtime, "DROP TRIGGER refuse_rename");
            }
            workspace.update(cx, |workspace, cx| workspace.new_recording(cx));
            settle(cx, |_| !started.borrow().is_empty());
            assert!(
                !cx.update(|_, cx| toasts::is_showing(RECORDING_MISSED, cx)),
                "{leave}"
            );
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_title_that_cannot_be_saved_says_the_waiting_recording_did_not_start(
        cx: &mut gpui::TestAppContext,
    ) {
        for listen in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
            cx.update(|_, cx| toasts::install(cx));
            let (started, _started) = recordings_started(&workspace, cx);
            let create = |listen, cx: &mut gpui::VisualTestContext| {
                workspace.update(cx, |workspace, cx| {
                    workspace.create_note(listen, None, "".into(), cx)
                });
                settle(cx, |cx| {
                    workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
                });
                workspace
                    .read_with(cx, |w, cx| w.visible_session(cx))
                    .unwrap()
            };
            let last = create(false, cx);
            workspace.update(cx, |workspace, cx| {
                workspace.note.update(cx, |note, cx| {
                    note.edit_title_draft("Last meeting".into(), cx)
                })
            });
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse_rename BEFORE UPDATE OF title ON sessions
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            );
            assert_eq!(create(listen, cx), last);
            assert!(workspace.read_with(cx, |w, cx| w.note.read(cx).has_unsaved_title(cx)));
            assert_eq!(*started.borrow(), []);
            assert_eq!(
                cx.update(|_, cx| toasts::is_showing(RECORDING_MISSED, cx)),
                listen
            );
            run_sql(&runtime, "DROP TRIGGER refuse_rename");
            let next = create(listen, cx);
            assert_ne!(next, last);
            assert_eq!(stored_title(&runtime, &last), "Last meeting");
            assert_eq!(
                *started.borrow(),
                if listen { vec![next] } else { Vec::new() }
            );
            assert!(!cx.update(|_, cx| toasts::is_showing(RECORDING_MISSED, cx)));
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn deleting_a_note_leaves_the_next_one_being_created_or_opened_alone(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let opened = |cx: &mut gpui::VisualTestContext| {
            let Route::Session(id) = workspace.read_with(cx, |w, _| w.current_route()) else {
                panic!("a new note opens at once");
            };
            id
        };
        let create = |cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.create_note(false, None, "".into(), cx)
            });
            opened(cx)
        };

        let release_deleted = hold(&runtime);
        let deleted = create(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&deleted), false, cx)
        });
        let stored = runtime.submit(|_| async { Ok(()) }).unwrap();
        let release_next = hold(&runtime);
        let next = create(cx);
        assert_ne!(next, deleted);
        release_deleted();
        futures::executor::block_on(stored.receive()).unwrap();
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |w, _| w.is_creating()));
        release_next();
        settle(cx, |cx| workspace.read_with(cx, |w, _| !w.is_creating()));
        assert_eq!(opened(cx), next);

        run_sql(
            &runtime,
            "CREATE TRIGGER reject_delete BEFORE UPDATE OF deleted_at ON sessions
             WHEN NEW.deleted_at IS NOT NULL BEGIN SELECT RAISE(ABORT, 'rejected'); END",
        );
        let other =
            futures::executor::block_on(runtime.create_note("Other".into()).unwrap().receive())
                .unwrap()
                .summary
                .id;
        let release_delete = hold(&runtime);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_notes(std::slice::from_ref(&next), false, cx)
        });
        let rejected = runtime.submit(|_| async { Ok(()) }).unwrap();
        let release_open = hold(&runtime);
        workspace.update(cx, |workspace, cx| {
            workspace.open_session(other.clone(), cx)
        });
        release_delete();
        futures::executor::block_on(rejected.receive()).unwrap();
        cx.run_until_parked();
        release_open();
        settle(cx, |cx| {
            workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        assert_eq!(opened(cx), other);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_that_cannot_be_stored_never_records_and_keeps_what_was_typed(
        cx: &mut gpui::TestAppContext,
    ) {
        for typed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
            let (started, _started) = recordings_started(&workspace, cx);
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse_note BEFORE INSERT ON sessions
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            );
            let release = hold(&runtime);
            workspace.update(cx, |workspace, cx| workspace.new_recording(cx));
            let Route::Session(id) = workspace.read_with(cx, |w, _| w.current_route()) else {
                panic!("the note waits for the database");
            };
            if typed {
                workspace.update(cx, |workspace, cx| {
                    workspace.note.update(cx, |note, cx| {
                        note.edit_title_draft("Typed early".into(), cx)
                    })
                });
            }
            release();
            settle(cx, |cx| {
                workspace.read_with(cx, |w, _| w.creating.is_none())
            });
            let route = workspace.read_with(cx, |w, _| w.current_route());
            if typed {
                assert_eq!(route, Route::Session(id.clone()));
                run_sql(&runtime, "DROP TRIGGER refuse_note");
                cx.executor().advance_clock(STORE_RETRY);
                cx.run_until_parked();
                drain(&runtime);
                workspace.update(cx, |workspace, cx| {
                    workspace.note.update(cx, |note, cx| note.rename(cx))
                });
                settle(cx, |cx| {
                    workspace.read_with(cx, |w, cx| !w.note.read(cx).has_unsaved_title(cx))
                });
                assert_eq!(stored_title(&runtime, &id), "Typed early");
            } else {
                assert_eq!(route, Route::Home);
            }
            assert_eq!(*started.borrow(), []);
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn a_title_entered_before_its_note_is_stored_saves_once_it_is(cx: &mut gpui::TestAppContext) {
        for saving in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse_note BEFORE INSERT ON sessions
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            );
            let release = hold(&runtime);
            workspace.update(cx, |workspace, cx| {
                workspace.create_note(false, None, "".into(), cx);
                workspace.note.update(cx, |note, cx| {
                    note.edit_title_draft("Typed early".into(), cx);
                    note.rename(cx);
                });
            });
            let Route::Session(id) = workspace.read_with(cx, |w, _| w.current_route()) else {
                panic!("the note waits for the database");
            };
            release();
            settle(cx, |cx| {
                workspace.read_with(cx, |w, cx| !w.is_creating() && !w.note.read(cx).is_busy())
            });
            run_sql(&runtime, "DROP TRIGGER refuse_note");
            let release = hold(&runtime);
            if saving {
                workspace.update(cx, |workspace, cx| {
                    workspace.note.update(cx, |note, cx| note.rename(cx))
                });
            }
            cx.executor().advance_clock(STORE_RETRY);
            cx.run_until_parked();
            release();
            settle(cx, |cx| {
                workspace.read_with(cx, |w, cx| !w.note.read(cx).has_unsaved_title(cx))
            });
            assert_eq!(
                stored_title(&runtime, &id),
                "Typed early",
                "saving: {saving}"
            );
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    #[gpui::test]
    fn an_open_note_is_stored_again_only_once_it_has_a_draft(cx: &mut gpui::TestAppContext) {
        for leave in ["stay", "home", "delete"] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse_note BEFORE INSERT ON sessions
             BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            );
            let release = hold(&runtime);
            let title = |text: &str, cx: &mut gpui::VisualTestContext| {
                workspace.update(cx, |workspace, cx| {
                    workspace
                        .note
                        .update(cx, |note, cx| note.edit_title_draft(text.into(), cx))
                })
            };
            workspace.update(cx, |workspace, cx| {
                workspace.create_note(false, None, "".into(), cx)
            });
            let Route::Session(id) = workspace.read_with(cx, |w, _| w.current_route()) else {
                panic!("the note waits for the database");
            };
            title("Untitled notex", cx);
            release();
            settle(cx, |cx| workspace.read_with(cx, |w, _| !w.is_creating()));
            title("Untitled note", cx);
            run_sql(&runtime, "DROP TRIGGER refuse_note");
            let release = hold(&runtime);
            let tick = |cx: &mut gpui::VisualTestContext| {
                cx.executor().advance_clock(STORE_RETRY);
                cx.run_until_parked();
            };
            tick(cx);
            match leave {
                "home" => workspace.update(cx, |workspace, cx| {
                    workspace.open_route(Route::Home, false, cx)
                }),
                "delete" => workspace.update(cx, |workspace, cx| {
                    workspace.delete_notes(std::slice::from_ref(&id), false, cx)
                }),
                _ => title("Typed later", cx),
            }
            release();
            tick(cx);
            drain(&runtime);
            if leave != "stay" {
                assert_eq!(
                    stored_titles(&runtime, &id),
                    Vec::<String>::new(),
                    "{leave}"
                );
                let _ = futures::executor::block_on(runtime.shutdown());
                continue;
            }
            workspace.update(cx, |workspace, cx| {
                workspace.note.update(cx, |note, cx| note.rename(cx))
            });
            settle(cx, |cx| {
                workspace.read_with(cx, |w, cx| !w.note.read(cx).has_unsaved_title(cx))
            });
            assert_eq!(stored_titles(&runtime, &id), ["Typed later"]);
            let _ = futures::executor::block_on(runtime.shutdown());
        }
    }

    struct MovedDuringCreate {
        title: String,
        route: Route,
        draft_kept: bool,
        first: Option<SessionId>,
        started: Vec<SessionId>,
        second: Result<Option<SessionId>, oneshot::Canceled>,
        titled: SessionId,
    }

    fn move_while_a_meeting_is_created(
        refuse_rename: bool,
        cx: &mut gpui::TestAppContext,
    ) -> MovedDuringCreate {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let open = |cx: &mut gpui::VisualTestContext| match workspace
            .read_with(cx, |w, _| w.current_route())
        {
            Route::Session(id) => Some(id),
            _ => None,
        };
        workspace.update(cx, |workspace, cx| {
            workspace.create_note(false, None, "".into(), cx)
        });
        settle(cx, |cx| {
            open(cx).is_some() && workspace.read_with(cx, |w, cx| w.visible_session(cx).is_some())
        });
        if refuse_rename {
            run_sql(
                &runtime,
                "CREATE TRIGGER refuse_rename BEFORE UPDATE OF title ON sessions
                 WHEN NEW.title = 'Drafted meanwhile' BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            );
        }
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
        let titled = open(cx).unwrap();
        note.update(cx, |note, cx| {
            note.edit_title_draft("Drafted meanwhile".into(), cx)
        });
        workspace.update(cx, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        let mut second = workspace.update(cx, |workspace, cx| workspace.create_meeting(cx));
        release();
        drain(&runtime);
        settle(cx, |cx| note.read_with(cx, |note, _| !note.is_busy()));
        drain(&runtime);
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.current_route() == Route::Calendar
                    || workspace.visible_session(cx).is_some()
            })
        });
        let title = stored_title(&runtime, &titled);
        let route = workspace.read_with(cx, |workspace, _| workspace.current_route());
        let draft_kept = note.read_with(cx, |note, cx| note.has_unsaved_title(cx));
        let first = first.try_recv().ok().flatten();
        let started = started.borrow().clone();
        let second = second.try_recv();
        let _ = futures::executor::block_on(runtime.shutdown());
        MovedDuringCreate {
            title,
            route,
            draft_kept,
            first,
            started,
            second,
            titled,
        }
    }

    #[gpui::test]
    fn a_move_while_a_meeting_is_created_saves_the_title_and_then_moves(
        cx: &mut gpui::TestAppContext,
    ) {
        let MovedDuringCreate {
            title,
            route,
            draft_kept,
            first,
            started,
            second,
            ..
        } = move_while_a_meeting_is_created(false, cx);
        assert_eq!(title, "Drafted meanwhile", "the move saves the title");
        assert_eq!(
            route,
            Route::Calendar,
            "the move goes through once the title is saved"
        );
        assert!(!draft_kept);
        assert_eq!(
            first, None,
            "the create finishing during the rename is not opened"
        );
        assert_eq!(started, Vec::<SessionId>::new(), "no meeting starts");
        assert_eq!(
            second,
            Err(oneshot::Canceled),
            "a second create during the first is refused"
        );
    }

    #[gpui::test]
    fn a_move_while_a_meeting_is_created_keeps_the_draft_when_the_title_save_fails(
        cx: &mut gpui::TestAppContext,
    ) {
        let MovedDuringCreate {
            title,
            route,
            draft_kept,
            first,
            started,
            second,
            titled,
        } = move_while_a_meeting_is_created(true, cx);
        assert_ne!(title, "Drafted meanwhile");
        assert_eq!(
            route,
            Route::Session(titled),
            "a failed title save keeps the tab"
        );
        assert!(draft_kept, "a failed title save keeps the draft");
        assert_eq!(first, None);
        assert_eq!(
            started,
            Vec::<SessionId>::new(),
            "no meeting starts on any note"
        );
        assert_eq!(second, Err(oneshot::Canceled));
    }

    #[gpui::test]
    fn a_move_waits_for_a_memo_draft_that_cannot_save_in_the_background(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        let elsewhere = SessionId("elsewhere".into());
        let route = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _| workspace.current_route())
        };
        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(elsewhere.clone(), true, cx);
            workspace.open_route(Route::Calendar, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            route(cx),
            Route::Home,
            "an unsaved memo with no editor keeps the tab"
        );
        workspace.update(cx, |workspace, cx| {
            workspace.set_session_dirty(elsewhere.clone(), false, cx);
            workspace.open_route(Route::Calendar, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(route(cx), Route::Calendar);
        let _ = futures::executor::block_on(runtime.shutdown());
    }
}
