use std::path::PathBuf;

use desktop_runtime::{
    DocumentSnapshot, OpenSession, Result, RuntimeHandle, ServiceError, SessionId,
};
use futures::future::BoxFuture;
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, KeyDownEvent, Pixels, Render, Subscription,
    WeakEntity, Window, div, prelude::*, px,
};

use crate::{
    application::toasts,
    chat::{
        ChatView,
        state::{ChatEvent, ChatMode},
    },
    contracts::{EditorEvent, EditorInit, LaneContext, WorkspaceEvent},
    editor::{EditorPane, EditorReadOnlyReason, FLUSH_NOT_READY, menu::EditorRequest},
    i18n::{UNSAVED_TEXT, action_error_or, message_resolved, service_error, tf_resolved},
    ui::theme::{system_font, theme},
    workspace::{NoteEvent, NoteView, WorkspaceView, navigation::Route},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CloseState {
    #[default]
    Open,
    WaitingForTitle,
    Flushing,
}

#[derive(Clone, Copy)]
enum CloseHold {
    Title,
    PausedTitle,
    Version,
    Draft,
}

pub struct NoteWindow {
    id: SessionId,
    window: gpui::AnyWindowHandle,
    app: Option<WeakEntity<crate::application::ApplicationView>>,
    runtime: RuntimeHandle,
    vault: PathBuf,
    note: Entity<NoteView>,
    editor: Option<Entity<EditorPane>>,
    chat: Entity<ChatView>,
    toasts: Entity<toasts::Toasts>,
    focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    close_state: CloseState,
    paused: bool,
    close_warning: Option<(gpui::SharedString, CloseHold)>,
    widened: Option<Pixels>,
    title: std::sync::Arc<str>,
    editor_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy)]
pub(crate) enum Unsaved {
    Note,
    Transcript,
}

fn window_title<'a>(title: &'a str, cx: &gpui::App) -> &'a str {
    if crate::application::lock::is_gated(cx) {
        "Anarlog"
    } else {
        title
    }
}

pub(crate) const NOTE_MIN_WIDTH: f32 = 420.;
const RIGHT_PANEL_MIN_WIDTH: f32 = 320.;

impl EventEmitter<EditorEvent> for NoteWindow {}
impl EventEmitter<EditorRequest> for NoteWindow {}
impl EventEmitter<WorkspaceEvent> for NoteWindow {}
impl EventEmitter<NoteEvent> for NoteWindow {}

impl NoteWindow {
    pub fn new(
        runtime: RuntimeHandle,
        session: OpenSession,
        vault: PathBuf,
        workspace: WeakEntity<WorkspaceView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let id = session.summary.id.clone();
        let main = workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).note().clone());
        let note = cx.new(|cx| {
            let mut note = NoteView::new(runtime.clone(), window, cx);
            note.set_standalone(main.as_ref(), cx);
            note
        });
        let toasts = toasts::window_stack(window.window_handle(), cx);
        let chat = cx.new(|cx| {
            let mut chat = ChatView::new(runtime.clone(), workspace, cx);
            chat.set_note(note.downgrade());
            chat.set_toasts(toasts.clone());
            chat.set_route(Route::Session(id.clone()), cx);
            chat
        });
        let title = session.summary.title.clone();
        window.set_window_title(window_title(&title, cx));
        let root = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = root.update(cx, |this, cx| this.close(window, cx));
            false
        });
        let subscriptions = vec![
            cx.on_focus_lost(window, |this, window, cx| {
                if this.input_blocked() {
                    this.focus.focus(window, cx);
                }
            }),
            cx.observe(&note, |this, _, cx| this.clear_settled_close_warning(cx)),
            cx.observe_in(&chat, window, |this, _, window, cx| {
                this.fit_right_panel(window, cx)
            }),
            cx.subscribe_in(
                &note,
                window,
                |this, _, event: &WorkspaceEvent, window, cx| match event {
                    WorkspaceEvent::OpenEditor {
                        session_id,
                        document,
                    } => this.open_editor(session_id, document, window, cx),
                    event => cx.emit(event.clone()),
                },
            ),
            cx.subscribe_in(
                &note,
                window,
                |this, _, event: &NoteEvent, window, cx| match event {
                    NoteEvent::TitleUpdated(session) => {
                        this.title = session.summary.title.clone();
                        this.clear_settled_close_warning(cx);
                        window.set_window_title(window_title(&this.title, cx));
                        if this.close_state == CloseState::WaitingForTitle {
                            this.close_state = CloseState::Open;
                            let quitting = this
                                .app
                                .as_ref()
                                .and_then(|app| app.upgrade())
                                .is_some_and(|app| app.read(cx).is_quitting());
                            if !quitting {
                                this.close(window, cx);
                            }
                        }
                    }
                    NoteEvent::RenameFailed if this.close_state == CloseState::WaitingForTitle => {
                        this.close_state = CloseState::Open;
                        this.show_close_warning(
                            CloseHold::Title,
                            message_resolved("Close paused; the title was not saved.", cx),
                            cx,
                        );
                    }
                    NoteEvent::Request(_) | NoteEvent::OpenTemplates | NoteEvent::Open(_) => {
                        cx.emit(event.clone())
                    }
                    _ => {}
                },
            ),
            cx.observe_global_in::<crate::application::lock::AppLock>(
                window,
                |this, window, cx| window.set_window_title(window_title(&this.title, cx)),
            ),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
            cx.subscribe(&note, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone())
            }),
            cx.subscribe(&note, |_, _, event: &EditorRequest, cx| {
                cx.emit(event.clone())
            }),
        ];
        note.update(cx, |note, cx| note.show(session, cx));
        Self {
            id,
            window: window.window_handle(),
            app: None,
            runtime,
            vault,
            note,
            editor: None,
            chat,
            toasts,
            focus: cx.focus_handle(),
            restore_focus: None,
            close_state: CloseState::Open,
            paused: false,
            close_warning: None,
            widened: None,
            title,
            editor_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn is_showing(
        window: gpui::AnyWindowHandle,
        session: &SessionId,
        cx: &gpui::App,
    ) -> bool {
        window
            .downcast::<Self>()
            .and_then(|window| window.read(cx).ok())
            .is_some_and(|view| {
                view.close_state == CloseState::Open
                    && view.note.read(cx).session_id() == Some(session)
            })
    }

    fn is_closing(&self) -> bool {
        self.close_state == CloseState::Flushing
    }

    fn input_blocked(&self) -> bool {
        self.paused || self.is_closing()
    }

    fn open_editor(
        &mut self,
        session_id: &SessionId,
        document: &DocumentSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paused = self.paused;
        let closing = self.is_closing();
        let editor = match &self.editor {
            Some(editor) if &editor.read(cx).init.session_id == session_id => editor.clone(),
            _ => {
                let init = EditorInit {
                    session_id: session_id.clone(),
                    document: document.clone(),
                    return_focus: self.focus.clone(),
                };
                let (runtime, vault) = (self.runtime.clone(), self.vault.clone());
                let editor = cx.new(|cx| {
                    let mut editor = EditorPane::new(LaneContext { runtime }, init, window, cx);
                    editor.configure_attachments(vault, cx);
                    editor.take_remote_revisions_when_blank();
                    if paused {
                        editor.lock_read_only(EditorReadOnlyReason::WritersPaused, cx);
                    }
                    if closing {
                        editor.lock_read_only(EditorReadOnlyReason::WindowClosing, cx);
                    }
                    editor
                });
                self.editor_subscriptions = vec![
                    cx.observe(&editor, |this, _, cx| this.clear_settled_close_warning(cx)),
                    cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
                        if matches!(event, EditorEvent::Typed) {
                            this.chat.update(cx, |chat, cx| chat.memo_typed(cx));
                        }
                        cx.emit(event.clone())
                    }),
                    cx.subscribe(&editor, |_, _, event: &EditorRequest, cx| {
                        cx.emit(event.clone())
                    }),
                ];
                self.editor = Some(editor.clone());
                editor
            }
        };
        self.note.update(cx, |note, cx| {
            note.set_content(session_id, editor.into(), cx)
        });
    }

    pub fn flush(
        &mut self,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, Result<()>> {
        self.flush_with_lock(read_only.then_some(EditorReadOnlyReason::WritersPaused), cx)
    }

    fn has_unsaved_title_or_version(&self, cx: &gpui::App) -> bool {
        let note = self.note.read(cx);
        note.has_unsaved_title(cx) || note.is_versions_busy()
    }

    pub fn flush_with_lock(
        &mut self,
        lock: Option<EditorReadOnlyReason>,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, Result<()>> {
        let flushed = self.flush_parts(lock, false, cx);
        Box::pin(async move { flushed.await.map_err(|(error, _)| error) })
    }

    fn flush_parts(
        &mut self,
        lock: Option<EditorReadOnlyReason>,
        leaving: bool,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, std::result::Result<(), (ServiceError, Unsaved)>> {
        let busy_before_lock = self.has_unsaved_title_or_version(cx);
        if let Some(reason) = lock {
            self.lock_read_only(reason, cx);
        }
        let busy = match lock {
            Some(EditorReadOnlyReason::WritersPaused) => busy_before_lock,
            _ => self.has_unsaved_title_or_version(cx),
        };
        if busy {
            return Box::pin(async { Err((ServiceError::Busy, Unsaved::Note)) });
        }
        let summaries = self
            .note
            .update(cx, |note, cx| note.flush_summaries_with_reason(None, cx));
        let transcript = self
            .note
            .update(cx, |note, cx| note.flush_transcript(false, cx));
        let memo = self
            .editor
            .as_ref()
            .filter(|editor| !(leaving && editor.read(cx).never_loaded()))
            .map(|editor| editor.update(cx, |editor, _| editor.flush()));
        let flushes = summaries
            .into_iter()
            .map(|flush| (flush, Unsaved::Note))
            .chain(
                transcript
                    .into_iter()
                    .map(|flush| (flush, Unsaved::Transcript)),
            )
            .chain(memo.map(|flush| (flush, Unsaved::Note)))
            .collect::<Vec<_>>();
        Box::pin(async move {
            for (flush, unsaved) in flushes {
                flush
                    .await
                    .map_err(|_| ServiceError::Closed)
                    .and_then(|result| result)
                    .map_err(|error| (error, unsaved))?;
            }
            Ok(())
        })
    }

    fn sync_input_blocked(&self, cx: &mut gpui::App) {
        crate::ui::a11y::set_window_input_blocked(self.window, self.input_blocked(), cx);
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) -> BoxFuture<'static, Result<()>> {
        let paused = self.pause_editors(false, cx);
        Box::pin(async move { paused.await.map_err(|(error, _)| error) })
    }

    pub(crate) fn pause_to_quit(
        &mut self,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, std::result::Result<(), (ServiceError, Unsaved)>> {
        self.pause_editors(true, cx)
    }

    fn pause_editors(
        &mut self,
        leaving: bool,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, std::result::Result<(), (ServiceError, Unsaved)>> {
        self.paused = true;
        self.sync_input_blocked(cx);
        cx.notify();
        self.flush_parts(Some(EditorReadOnlyReason::WritersPaused), leaving, cx)
    }

    pub(crate) fn quit_error(
        &self,
        error: ServiceError,
        unsaved: Unsaved,
        cx: &gpui::App,
    ) -> ServiceError {
        match unsaved {
            Unsaved::Note => self.flush_error(error, cx),
            Unsaved::Transcript => self.note.read(cx).transcript_quit_error(error, cx),
        }
    }

    pub(crate) fn flush_error(&self, error: ServiceError, cx: &gpui::App) -> ServiceError {
        match &self.editor {
            _ if matches!(error, ServiceError::Busy) => error,
            Some(editor) if editor.read(cx).has_failed_save() => {
                editor.read(cx).flush_error(error, cx)
            }
            _ => self.note.read(cx).flush_error(error, cx),
        }
    }

    pub fn note(&self) -> Entity<NoteView> {
        self.note.clone()
    }

    pub fn lock_read_only(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        self.note
            .update(cx, |note, cx| note.lock_summaries(reason, cx));
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.lock_read_only(reason, cx));
        }
    }

    pub fn unlock_read_only(&mut self, reason: EditorReadOnlyReason, cx: &mut Context<Self>) {
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.unlock_read_only(reason, cx));
        }
        self.note
            .update(cx, |note, cx| note.unlock_summaries(reason, cx));
    }

    pub fn resume(&mut self, cx: &mut Context<Self>) {
        self.paused = false;
        self.clear_settled_close_warning(cx);
        self.sync_input_blocked(cx);
        self.unlock_read_only(EditorReadOnlyReason::WritersPaused, cx);
        cx.notify();
    }

    pub fn reveal_transcript_conflict(&mut self, cx: &mut Context<Self>) -> bool {
        self.note
            .update(cx, |note, cx| note.reveal_transcript_conflict(cx))
    }

    pub(crate) fn set_app(&mut self, app: WeakEntity<crate::application::ApplicationView>) {
        self.app = Some(app);
    }

    fn capture_input_block_key(
        &mut self,
        event: &KeyDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.input_blocked() {
            return;
        }
        if crate::application::is_quit_shortcut(&event.keystroke) {
            if let Some(app) = &self.app
                && app
                    .update(cx, |app, cx| app.handle_quit_shortcut_key_down(event, cx))
                    .unwrap_or(false)
            {
                cx.stop_propagation();
            }
            return;
        }
        cx.stop_propagation();
    }

    #[cfg(test)]
    pub(crate) fn is_editor_loaded(&self, cx: &gpui::App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.read(cx).is_loaded())
    }

    #[cfg(test)]
    pub(crate) fn editor(&self) -> Option<Entity<EditorPane>> {
        self.editor.clone()
    }

    #[cfg(test)]
    pub(crate) fn close_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn close_warning(&self, cx: &gpui::App) -> Option<String> {
        self.toasts
            .read(cx)
            .message(&self.close_warning.as_ref()?.0)
    }

    fn has_unsaved_draft(&self, cx: &gpui::App) -> bool {
        let note = self.note.read(cx);
        note.has_unsaved_title(cx)
            || note.has_unsaved_summary(cx)
            || note.has_unsaved_transcript(cx)
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.read(cx).is_dirty())
    }

    fn show_flush_refused(
        &mut self,
        error: &ServiceError,
        revealed_transcript: bool,
        cx: &mut Context<Self>,
    ) {
        let unsaved = self.has_unsaved_draft(cx);
        let not_ready =
            matches!(error, ServiceError::Failed(message) if message.as_ref() == FLUSH_NOT_READY);
        let load_failed = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.read(cx).load_failed());
        let reason = match (unsaved, not_ready) {
            (true, true) => service_error(error, cx),
            (true, false) => action_error_or(error, UNSAVED_TEXT, cx),
            (false, true) if load_failed => message_resolved("This note is unavailable.", cx),
            (false, true) => message_resolved("The note is still loading.", cx),
            (false, false) => action_error_or(error, "Something went wrong. Try again.", cx),
        };
        let warning = if unsaved {
            let template = if revealed_transcript {
                "Close paused; review transcript draft: {error}"
            } else {
                "Close paused; draft retained: {error}"
            };
            tf_resolved(template, &[("error", &reason.0)], cx)
        } else {
            reason
        };
        self.show_close_warning(CloseHold::Draft, warning, cx);
    }

    fn show_close_warning(
        &mut self,
        hold: CloseHold,
        (message, locale): (String, &'static str),
        cx: &mut Context<Self>,
    ) {
        let warning = toasts::Toast::error(message).locale(locale);
        self.clear_close_warning(cx);
        self.close_warning = Some((warning.id_ref().clone(), hold));
        toasts::show_in(&self.toasts, warning, cx);
    }

    fn clear_close_warning(&mut self, cx: &mut Context<Self>) {
        if let Some((warning, _)) = self.close_warning.take() {
            self.toasts
                .update(cx, |toasts, cx| toasts.close(warning, cx));
        }
    }

    fn clear_settled_close_warning(&mut self, cx: &mut Context<Self>) {
        let Some((_, hold)) = &self.close_warning else {
            return;
        };
        let note = self.note.read(cx);
        let holds = match hold {
            CloseHold::Title => note.has_unsaved_title(cx),
            CloseHold::PausedTitle => self.paused && note.has_unsaved_title(cx),
            CloseHold::Version => note.is_versions_busy(),
            CloseHold::Draft => {
                self.has_unsaved_draft(cx)
                    || self.editor.as_ref().is_some_and(|editor| {
                        let editor = editor.read(cx);
                        !editor.is_loaded() && !editor.never_loaded()
                    })
            }
        };
        if !holds {
            self.clear_close_warning(cx);
        }
    }

    fn wait_for_unsaved_title(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.note.read(cx).has_unsaved_title(cx) {
            return false;
        }
        if self.paused {
            self.show_close_warning(
                CloseHold::PausedTitle,
                message_resolved(
                    "Close paused; writers are paused with an unsaved title.",
                    cx,
                ),
                cx,
            );
        } else {
            self.close_state = CloseState::WaitingForTitle;
            self.note.update(cx, |note, cx| note.rename(cx));
        }
        true
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_closing() {
            return;
        }
        if self.note.read(cx).is_versions_busy() {
            self.show_close_warning(
                CloseHold::Version,
                message_resolved(
                    "Close paused; finish resolving or restoring this note first.",
                    cx,
                ),
                cx,
            );
            return;
        }
        if self.wait_for_unsaved_title(cx) {
            return;
        }
        self.lock_read_only(EditorReadOnlyReason::WindowClosing, cx);
        if self.wait_for_unsaved_title(cx) {
            self.unlock_read_only(EditorReadOnlyReason::WindowClosing, cx);
            return;
        }
        self.close_state = CloseState::Flushing;
        self.sync_input_blocked(cx);
        cx.notify();
        let flush = self.flush_parts(None, true, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = flush.await.map_err(|(error, _)| error);
            let _ = this.update_in(cx, |this, window, cx| {
                this.close_state = CloseState::Open;
                this.unlock_read_only(EditorReadOnlyReason::WindowClosing, cx);
                match result {
                    Ok(()) if this.note.read(cx).has_unsaved_title(cx) => {
                        this.sync_input_blocked(cx);
                        this.close(window, cx);
                    }
                    Ok(()) => {
                        crate::ui::a11y::set_window_input_blocked(this.window, false, cx);
                        window.remove_window();
                    }
                    Err(error) => {
                        this.sync_input_blocked(cx);
                        let revealed_transcript = this.reveal_transcript_conflict(cx);
                        tracing::debug!(%error, "note window kept open");
                        this.show_flush_refused(&error, revealed_transcript, cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn fit_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.chat.read(cx).mode() == ChatMode::RightPanelOpen;
        let mut size = window.viewport_size();
        if open && self.widened.is_none() {
            let deficit = px(NOTE_MIN_WIDTH + RIGHT_PANEL_MIN_WIDTH) - size.width;
            self.widened = Some(deficit.max(px(0.)));
            if deficit > px(0.) {
                size.width += deficit;
                window.resize(size);
            }
        } else if !open
            && let Some(widened) = self.widened.take()
            && widened > px(0.)
        {
            size.width -= widened;
            window.resize(size);
        }
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .note
            .update(cx, |note, cx| note.dismiss_live_transcript(cx))
        {
            return;
        }
        if self.chat.read(cx).mode() != ChatMode::FloatingClosed {
            self.chat
                .update(cx, |chat, cx| chat.event(ChatEvent::Close, window, cx));
        } else {
            self.close(window, cx);
        }
    }
}

impl Render for NoteWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let input_blocked = self.input_blocked();
        self.sync_input_blocked(cx);
        let lock_gate = crate::application::lock::gate(window, cx);
        self.toasts
            .update(cx, |toasts, cx| toasts.set_hidden(lock_gate.is_some(), cx));
        if input_blocked {
            if self.restore_focus.is_none()
                && let Some(focused) = window.focused(cx)
                && focused != self.focus
                && focused.is_rendered(window)
            {
                self.restore_focus = Some(focused);
            }
            if window
                .focused(cx)
                .is_none_or(|focused| !focused.is_rendered(window))
                || (self.focus.is_rendered(window) && !self.focus.contains_focused(window, cx))
            {
                self.focus.focus(window, cx);
            }
        } else {
            let restore = self.restore_focus.take();
            if self.focus.is_focused(window) {
                if lock_gate.is_some() {
                    window.blur(cx);
                } else if let Some(previous) =
                    restore.filter(|handle| handle != &self.focus && handle.is_rendered(window))
                {
                    previous.focus(window, cx);
                }
            }
        }
        let body = if let Some(gate) = lock_gate {
            div()
                .id("note-window")
                .size_full()
                .font_family(system_font(cx))
                .when(input_blocked, |view| view.track_focus(&self.focus))
                .capture_key_down(cx.listener(Self::capture_input_block_key))
                .child(gate)
                .into_any_element()
        } else {
            let route = Route::Session(self.id.clone());
            let chat_panel = crate::chat::right_panel(&self.chat, window, cx);
            let shown = crate::chat::dock_shown(&self.chat, window, cx);
            let (record, live_transcript) = self
                .note
                .update(cx, |note, cx| note.dock(shown, window, cx));
            let overlay = crate::chat::overlay(
                &self.chat,
                &route,
                record,
                live_transcript,
                None,
                window,
                cx,
            );
            let inset = crate::chat::overlay_inset(&self.chat, &overlay, window, cx);
            self.note
                .update(cx, |note, cx| note.set_bottom_inset(inset, cx));
            div()
                .id("note-window")
                .relative()
                .size_full()
                .flex()
                .font_family(system_font(cx))
                .text_color(colors.foreground)
                .bg(colors.card)
                .track_focus(&self.focus)
                .capture_key_down(cx.listener(Self::capture_input_block_key))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    let modifiers = event.keystroke.modifiers;
                    if event.keystroke.key == "escape" {
                        this.escape(window, cx);
                        cx.stop_propagation();
                    } else if event.keystroke.key == "tab"
                        && !modifiers.control
                        && !modifiers.alt
                        && !modifiers.platform
                        && !modifiers.function
                        && this.close_state == CloseState::Open
                        && this.focus.is_focused(window)
                        && this
                            .note
                            .update(cx, |note, cx| note.tab_to_text(window, cx))
                    {
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .id("note-window-content-scope")
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .when(input_blocked, |view| {
                            view.role(gpui::Role::Group)
                                .a11y_synthetic_children(|builder| {
                                    let node = builder.parent_node();
                                    node.set_hidden();
                                    node.set_disabled();
                                })
                                .capture_any_mouse_down(|_, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                })
                                .capture_any_mouse_up(|_, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                })
                        })
                        .child(
                            div()
                                .relative()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .bg(colors.card)
                                .when(!cfg!(target_os = "macos"), |card| {
                                    card.border_1()
                                        .border_t_0()
                                        .when(chat_panel.is_some(), |card| card.border_r_0())
                                        .border_color(colors.border)
                                })
                                .child(div().flex_1().min_h_0().child(self.note.clone()))
                                .children(overlay),
                        )
                        .children(chat_panel)
                        .when(input_blocked, |view| {
                            view.child(
                                div()
                                    .id("note-window-input-block")
                                    .absolute()
                                    .inset_0()
                                    .bg(colors.background.opacity(0.35))
                                    .occlude()
                                    .on_any_mouse_down(|_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .on_scroll(|_, _, cx| {
                                        cx.stop_propagation();
                                    }),
                            )
                        }),
                )
                .child(self.toasts.clone())
                .children(crate::platform::windows::window_controls_area(cx))
                .into_any_element()
        };
        let body = if cfg!(target_os = "linux")
            && let Some(strip) =
                crate::application::chrome::window_strip(None, Self::close, window, cx)
        {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(strip)
                .child(div().flex_1().min_h_0().child(body))
                .into_any_element()
        } else {
            body
        };
        crate::i18n::locale_scope("note-window-locale-root", crate::i18n::SOURCE_LOCALE, body)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use desktop_runtime::Profile;
    use futures::executor::block_on;
    use gpui::{EntityInputHandler, TestAppContext};

    use super::*;

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..600 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("note window did not settle");
    }

    fn standalone(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        RuntimeHandle,
        Entity<NoteWindow>,
        &mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("note-window.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(runtime.create_note("Standalone".into()).unwrap().receive()).unwrap();
        let runtime_view = runtime.clone();
        let vault = directory.path().to_path_buf();
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            NoteWindow::new(
                runtime_view,
                open,
                vault,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        (directory, runtime, note_window, cx)
    }

    #[gpui::test]
    fn a_note_windows_toasts_hold_while_the_app_lock_hides_them(cx: &mut TestAppContext) {
        use crate::application::{
            lock::AppLock,
            toasts::{self, Toast},
        };
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("note-window.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(runtime.create_note("Standalone".into()).unwrap().receive()).unwrap();
        let runtime_view = runtime.clone();
        let vault = directory.path().to_path_buf();
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            NoteWindow::new(
                runtime_view,
                open,
                vault,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let stack = note_window.read_with(cx, |win, _| win.toasts.clone());
        cx.update(|_, cx| {
            toasts::show_in(&stack, Toast::warning("No speech detected").id("voice"), cx)
        });
        let left = |cx: &mut gpui::VisualTestContext| {
            stack.read_with(cx, |stack, _| stack.time_left("voice").unwrap())
        };
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        };

        cx.update(|_, cx| cx.set_global(AppLock::default()));
        draw(cx);
        let held = left(cx);
        std::thread::sleep(Duration::from_millis(20));
        draw(cx);
        assert_eq!(left(cx), held, "the lock holds the timer");

        cx.update(|_, cx| cx.remove_global::<AppLock>());
        draw(cx);
        std::thread::sleep(Duration::from_millis(20));
        assert!(left(cx) < held, "the timer runs again once unlocked");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn flush_without_read_only_preserves_locks_and_failed_close_while_paused_keeps_pause(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("note-window.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(runtime.create_note("Standalone".into()).unwrap().receive()).unwrap();
        let doc_id = open.note.as_ref().unwrap().id.clone();

        let runtime_view = runtime.clone();
        let vault = directory.path().to_path_buf();
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            NoteWindow::new(
                runtime_view,
                open,
                vault,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        settle(cx, |cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        let editor = note_window.read_with(cx, |win, _| win.editor().unwrap());

        editor.update(cx, |editor, cx| {
            editor.lock_read_only(EditorReadOnlyReason::BriefGenerating, cx);
            editor.lock_read_only(EditorReadOnlyReason::WritersPaused, cx);
            editor.lock_read_only(EditorReadOnlyReason::WindowClosing, cx);
        });
        let flushed = note_window.update(cx, |win, cx| win.flush(false, cx));
        block_on(flushed).unwrap();
        editor.read_with(cx, |editor, _| {
            assert!(editor.is_read_only());
            assert!(editor.has_read_only_reason(EditorReadOnlyReason::BriefGenerating));
            assert!(editor.has_read_only_reason(EditorReadOnlyReason::WritersPaused));
            assert!(editor.has_read_only_reason(EditorReadOnlyReason::WindowClosing));
        });
        editor.update(cx, |editor, cx| {
            editor.unlock_read_only(EditorReadOnlyReason::BriefGenerating, cx);
            editor.unlock_read_only(EditorReadOnlyReason::WritersPaused, cx);
            editor.unlock_read_only(EditorReadOnlyReason::WindowClosing, cx);
        });
        assert!(!editor.read_with(cx, |editor, _| editor.is_read_only()));

        editor.update_in(cx, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "composing",
                None,
                window,
                cx,
            );
        });
        let paused_flush = note_window.update(cx, |win, cx| win.pause(cx));
        assert!(block_on(paused_flush).is_err());
        note_window.read_with(cx, |win, _| assert!(win.paused));
        assert!(editor.read_with(cx, |editor, _| {
            editor.has_read_only_reason(EditorReadOnlyReason::WritersPaused)
        }));

        note_window.update_in(cx, |win, window, cx| win.close(window, cx));
        settle(cx, |cx| {
            note_window.read_with(cx, |win, cx| {
                win.close_state == CloseState::Open
                    && win
                        .close_warning(cx)
                        .is_some_and(|warning| warning.contains("Close paused"))
            })
        });
        note_window.update_in(cx, |win, window, cx| {
            assert!(
                win.paused,
                "failed close while paused must not unpause the window"
            );
            assert!(win.input_blocked());
            assert!(crate::ui::a11y::is_window_input_blocked(window, cx));
        });
        editor.read_with(cx, |editor, _| {
            assert!(editor.is_read_only());
            assert!(editor.has_read_only_reason(EditorReadOnlyReason::WritersPaused));
            assert!(!editor.has_read_only_reason(EditorReadOnlyReason::WindowClosing));
        });

        note_window.update(cx, |win, cx| win.resume(cx));
        editor.update_in(cx, |editor, window, cx| {
            EntityInputHandler::unmark_text(editor, window, cx);
        });
        let saved = editor.update(cx, |editor, _| editor.flush());
        block_on(saved).unwrap().unwrap();
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });

        block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query("DELETE FROM session_documents WHERE id = ?")
                        .bind(doc_id.0.as_ref())
                        .execute(services.db.pool())
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, |cx| {
            editor.read_with(cx, |editor, _| {
                editor.has_read_only_reason(EditorReadOnlyReason::RemotelyDeleted)
            })
        });
        let flushed = note_window.update(cx, |win, cx| win.flush(false, cx));
        block_on(flushed).unwrap();
        editor.read_with(cx, |editor, _| {
            assert!(editor.is_read_only());
            assert!(editor.has_read_only_reason(EditorReadOnlyReason::RemotelyDeleted));
        });

        drop((editor, note_window));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_refused_close_gives_the_reason_without_the_storage_error(cx: &mut TestAppContext) {
        let (_directory, runtime, note_window, cx) = standalone(cx);
        let refused = |cx: &mut gpui::VisualTestContext| {
            note_window.update_in(cx, |win, window, cx| {
                win.clear_close_warning(cx);
                win.close(window, cx);
            });
            settle(cx, |cx| {
                note_window.read_with(cx, |win, cx| win.close_warning(cx).is_some())
            });
            note_window
                .read_with(cx, |win, cx| win.close_warning(cx))
                .unwrap()
        };
        let run = |statement: &'static str| {
            block_on(
                runtime
                    .submit(move |services| async move {
                        sqlx::raw_sql(statement)
                            .execute(services.db.pool())
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };

        settle(cx, |cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });

        let editor = note_window.read_with(cx, |win, _| win.editor().unwrap());
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "\u{d55c}", None, window, cx);
        });
        assert_eq!(
            refused(cx),
            "Close paused; draft retained: Finish composition and loading before flushing the editor"
        );

        run(
            "CREATE TRIGGER refuse_text BEFORE UPDATE ON session_documents
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END",
        );
        editor.update_in(cx, |editor, window, cx| editor.unmark_text(window, cx));
        assert_eq!(
            refused(cx),
            "Close paused; draft retained: Your disk is full. Free up some space, then try again."
        );

        let note = note_window.read_with(cx, |win, _| win.note());
        note.update(cx, |note, cx| {
            note.edit_title_draft("Renamed".into(), cx);
            note.rename(cx);
        });
        settle(cx, |cx| {
            note_window.read_with(cx, |win, _| win.title.as_ref() == "Renamed")
        });
        assert!(note_window.read_with(cx, |win, cx| win.close_warning(cx).is_some()));

        run("DROP TRIGGER refuse_text");
        editor.update(cx, |editor, cx| editor.retry_save(cx));
        settle(cx, |cx| {
            note_window.read_with(cx, |win, cx| win.close_warning(cx).is_none())
        });
        assert!(!editor.read_with(cx, |editor, _| editor.is_dirty()));

        note_window.update_in(cx, |win, window, cx| {
            drop(win.pause(cx));
            note.update(cx, |note, cx| note.edit_title_draft("Paused".into(), cx));
            win.close(window, cx);
            assert_eq!(
                win.close_warning(cx).as_deref(),
                Some("Close paused; writers are paused with an unsaved title.")
            );
            win.resume(cx);
            assert!(win.close_warning(cx).is_none());
        });
        drop((editor, note, note_window));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_window_passes_routes_its_note_opens_to_the_main_window(cx: &mut TestAppContext) {
        let (_directory, runtime, note_window, cx) = standalone(cx);
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&note_window, move |_, event: &NoteEvent, _| {
                if let NoteEvent::Open(route) = event {
                    seen.borrow_mut().push(route.clone());
                }
            })
        });

        let note = note_window.read_with(cx, |win, _| win.note());
        note.update(cx, |_, cx| cx.emit(NoteEvent::Open(Route::settings("ai"))));
        cx.run_until_parked();

        assert_eq!(*opened.borrow(), [Route::settings("ai")]);
        drop((note, note_window));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_dock_leaves_while_the_memo_is_typed_in_and_returns_on_pause_or_pointer(
        cx: &mut TestAppContext,
    ) {
        let (_directory, runtime, note_window, cx) = standalone(cx);
        cx.simulate_resize(gpui::size(px(600.), px(500.)));
        settle(cx, |cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        let editor = note_window.read_with(cx, |win, _| win.editor().unwrap());
        let dock_top = |cx: &mut gpui::VisualTestContext, after: u64| {
            cx.executor().advance_clock(Duration::from_millis(after));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            cx.debug_bounds("chat-cta").unwrap().top()
        };
        let compose = |cx: &mut gpui::VisualTestContext, text: &str| {
            editor.update_in(cx, |editor, window, cx| {
                editor.replace_and_mark_text_in_range(None, text, None, window, cx);
            });
        };
        let rest = dock_top(cx, 0);

        cx.simulate_click(gpui::point(px(300.), px(200.)), gpui::Modifiers::none());
        assert_eq!(dock_top(cx, 800), rest, "focus alone keeps the dock");

        compose(cx, "\u{d558}");
        let leaving = dock_top(cx, 100);
        assert!(rest < leaving && leaving < px(500.));
        assert!(dock_top(cx, 700) >= px(500.));
        compose(cx, "\u{d55c}");
        assert!(
            dock_top(cx, 1100) >= px(500.),
            "each edit restarts the pause"
        );
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("notes".into()));
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "\u{d55c}", window, cx);
        });
        dock_top(cx, 900);
        cx.simulate_keystrokes("secondary-v");
        assert!(dock_top(cx, 900) >= px(500.), "a paste restarts the pause");
        compose(cx, "\u{ae00}");
        dock_top(cx, 1300);
        assert_eq!(dock_top(cx, 800), rest);
        assert!(editor.update_in(cx, |editor, window, cx| {
            editor.marked_text_range(window, cx).is_some()
        }));

        compose(cx, "\u{ae00}\u{c790}");
        assert!(dock_top(cx, 800) >= px(500.));
        cx.simulate_mouse_move(
            gpui::point(px(300.), px(470.)),
            None,
            gpui::Modifiers::none(),
        );
        assert_eq!(dock_top(cx, 800), rest, "the pointer brings the dock back");

        let saved = editor.update_in(cx, |editor, window, cx| {
            editor.unmark_text(window, cx);
            editor.flush()
        });
        block_on(saved).unwrap().unwrap();
        drop((editor, note_window));
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn standalone_close_is_blocked_while_version_operation_is_in_flight(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("note-window-versions.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let open = block_on(runtime.create_note("Standalone".into()).unwrap().receive()).unwrap();
        let session_id = open.summary.id.clone();

        block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO e2ee_field_conflicts (id, table_name, row_id, field_name, value_json)
                             VALUES ('c1', 'sessions', ?, 'title', '\"Remote title\"')"
                                .into(),
                            vec![serde_json::json!(session_id)],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let runtime_view = runtime.clone();
        let vault = directory.path().to_path_buf();
        let note_window = cx.add_window(|window, cx| {
            NoteWindow::new(
                runtime_view,
                open,
                vault,
                WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let settle_app = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
            for _ in 0..600 {
                cx.run_until_parked();
                if done(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("note window did not settle");
        };
        settle_app(cx, &|cx| {
            note_window
                .read_with(cx, |win, cx| {
                    win.is_editor_loaded(cx) && win.note().read(cx).version_conflicts_len() == 1
                })
                .unwrap_or(false)
        });
        let editor = note_window
            .read_with(cx, |win, _| win.editor().unwrap())
            .unwrap();
        let window_handle: gpui::AnyWindowHandle = note_window.into();

        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let gate = runtime
            .submit(move |_| async move {
                let _ = gate_rx.await;
                Ok(())
            })
            .unwrap();

        let note = note_window.read_with(cx, |win, _| win.note()).unwrap();
        cx.update(|cx| note.update(cx, |note, cx| note.keep_this_version_for_test(cx)));
        assert!(cx.read(|cx| note.read(cx).is_versions_busy()));

        note_window
            .update(cx, |win, window, cx| {
                win.close(window, cx);
                assert_eq!(win.close_state, CloseState::Open);
                assert!(!win.input_blocked());
                assert!(!crate::ui::a11y::is_window_input_blocked(window, cx));
                assert!(win.close_warning(cx).is_some());
            })
            .unwrap();
        assert!(!cx.read(|cx| {
            editor
                .read(cx)
                .has_read_only_reason(EditorReadOnlyReason::WindowClosing)
        }));
        cx.run_until_parked();
        assert!(
            cx.read(|cx| cx.windows().contains(&window_handle)),
            "standalone window must stay open while version operation is in flight"
        );
        let flush_while_busy = note_window
            .update(cx, |win, _, cx| win.flush_with_lock(None, cx))
            .unwrap();
        assert!(matches!(
            block_on(flush_while_busy),
            Err(ServiceError::Busy)
        ));

        gate_tx.send(()).unwrap();
        block_on(gate.receive()).unwrap();
        settle_app(cx, &|cx| cx.read(|cx| !note.read(cx).is_versions_busy()));
        note_window
            .update(cx, |win, window, cx| win.close(window, cx))
            .unwrap();
        settle_app(cx, &|cx| {
            !cx.read(|cx| cx.windows().contains(&window_handle))
        });

        drop((editor, note));
        block_on(runtime.shutdown()).unwrap();
    }
}
