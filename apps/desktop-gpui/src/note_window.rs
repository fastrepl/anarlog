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
    chat::{
        ChatView,
        state::{ChatEvent, ChatMode},
    },
    contracts::{EditorEvent, EditorInit, LaneContext, WorkspaceEvent},
    editor::{EditorPane, menu::EditorRequest},
    ui::theme::{system_font, theme},
    workspace::{NoteEvent, NoteView, WorkspaceView, navigation::Route},
};

/// Shipping's standalone note window (`routes/app/note.$sessionId.tsx`): the whole note with
/// its chat. Navigation, meeting and product requests go to the main window.
pub struct NoteWindow {
    id: SessionId,
    window: gpui::AnyWindowHandle,
    app: Option<WeakEntity<crate::application::ApplicationView>>,
    runtime: RuntimeHandle,
    vault: PathBuf,
    note: Entity<NoteView>,
    editor: Option<Entity<EditorPane>>,
    chat: Entity<ChatView>,
    focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    closing: bool,
    /// Writers are paused or the app is quitting: the note and its chat stay visible under an
    /// input/accessibility-blocking overlay so nothing here can write until relaunch or resume.
    paused: bool,
    /// Closing waits for an unsaved title to save first.
    close_after_title: bool,
    status: String,
    /// Width added so the note keeps its minimum beside the chat's right panel.
    widened: Option<Pixels>,
    editor_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

/// Shipping's `STANDALONE_NOTE_SURFACE_MIN_WIDTH_PX` and the right panel's minimum.
const NOTE_MIN_WIDTH: f32 = 420.;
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
        let note = cx.new(|cx| {
            let mut note = NoteView::new(runtime.clone(), window, cx);
            note.set_standalone();
            note
        });
        let chat = cx.new(|cx| {
            let mut chat = ChatView::new(runtime.clone(), workspace, cx);
            chat.set_note(note.downgrade());
            chat.set_route(Route::Session(id.clone()), cx);
            chat
        });
        window.set_window_title(&session.summary.title);
        let root = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = root.update(cx, |this, cx| this.close(window, cx));
            false
        });
        let subscriptions = vec![
            cx.on_focus_lost(window, |this, window, cx| {
                if this.paused || this.closing {
                    this.focus.focus(window, cx);
                }
            }),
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
                        window.set_window_title(&session.summary.title);
                        if std::mem::take(&mut this.close_after_title) {
                            this.close(window, cx);
                        }
                    }
                    NoteEvent::RenameFailed if std::mem::take(&mut this.close_after_title) => {
                        this.status = "Close paused; the title was not saved.".into();
                        cx.notify();
                    }
                    NoteEvent::Request(_) | NoteEvent::OpenTemplates => cx.emit(event.clone()),
                    _ => {}
                },
            ),
            // Summary editors' links and chips go where the memo's do.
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
            focus: cx.focus_handle(),
            restore_focus: None,
            closing: false,
            paused: false,
            close_after_title: false,
            status: String::new(),
            widened: None,
            editor_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// The memo editor, which the note view shows as its content.
    fn open_editor(
        &mut self,
        session_id: &SessionId,
        document: &DocumentSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                    editor
                });
                self.editor_subscriptions = vec![
                    cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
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
        if self.note.read(cx).has_unsaved_title(cx) {
            return Box::pin(async { Err(ServiceError::Busy) });
        }
        let mut flushes = self
            .note
            .update(cx, |note, cx| note.flush_summaries(read_only, cx));
        flushes.extend(
            self.note
                .update(cx, |note, cx| note.flush_transcript(read_only, cx)),
        );
        if let Some(editor) = &self.editor {
            flushes.push(editor.update(cx, |editor, cx| {
                editor.set_read_only(read_only, cx);
                editor.flush()
            }));
        }
        Box::pin(async move {
            for flush in flushes {
                flush.await.map_err(|_| ServiceError::Closed)??;
            }
            Ok(())
        })
    }

    fn sync_input_blocked(&self, cx: &mut gpui::App) {
        crate::ui::a11y::set_window_input_blocked(self.window, self.paused || self.closing, cx);
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) -> BoxFuture<'static, Result<()>> {
        self.paused = true;
        self.sync_input_blocked(cx);
        cx.notify();
        self.flush(true, cx)
    }

    pub fn note(&self) -> Entity<NoteView> {
        self.note.clone()
    }

    pub fn resume(&mut self, cx: &mut Context<Self>) {
        self.paused = false;
        self.sync_input_blocked(cx);
        cx.notify();
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_read_only(false, cx));
        }
        self.note.update(cx, |note, cx| note.resume_summaries(cx));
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
        if !(self.paused || self.closing) {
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
    pub(crate) fn status(&self) -> &str {
        &self.status
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        if self.note.read(cx).has_unsaved_title(cx) {
            self.close_after_title = true;
            self.note.update(cx, |note, cx| note.rename(cx));
            return;
        }
        self.closing = true;
        self.sync_input_blocked(cx);
        self.status.clear();
        cx.notify();
        let flush = self.flush(true, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = flush.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.closing = false;
                match result {
                    Ok(()) => {
                        crate::ui::a11y::set_window_input_blocked(this.window, false, cx);
                        window.remove_window();
                    }
                    Err(error) => {
                        this.resume(cx);
                        let revealed_transcript = this.reveal_transcript_conflict(cx);
                        this.status = if revealed_transcript {
                            format!("Close paused; review transcript draft: {error}")
                        } else {
                            format!("Close paused; draft retained: {error}")
                        };
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Shipping widens the window when the right panel would squeeze the note, and gives the
    /// width back when the panel closes.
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

    /// Shipping's Escape closes the chat first, then the window.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let input_blocked = self.paused || self.closing;
        self.sync_input_blocked(cx);
        let lock_gate = crate::application::lock::gate(window, cx);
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
        // Shipping wraps every window in `AppLockGate`; the note and its chat hide with the app.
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
            div()
                .id("note-window")
                .relative()
                .size_full()
                .flex()
                .font_family(system_font(cx))
                .text_color(colors.foreground)
                .bg(colors.background)
                .track_focus(&self.focus)
                .capture_key_down(cx.listener(Self::capture_input_block_key))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.escape(window, cx);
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
                            // Shipping's `MainPanel`: a bordered card.
                            div()
                                .relative()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .child(div().flex_1().min_h_0().child(self.note.clone()))
                                .when(!self.status.is_empty(), |card| {
                                    card.child(
                                        div()
                                            .px_3()
                                            .py_1()
                                            .text_xs()
                                            .text_color(colors.muted_foreground)
                                            .child(self.status.clone()),
                                    )
                                })
                                .children(crate::chat::overlay(&self.chat, &route, window, cx)),
                        )
                        .children(crate::chat::right_panel(&self.chat, window, cx))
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
                .into_any_element()
        };
        crate::i18n::locale_scope("note-window-locale-root", crate::i18n::SOURCE_LOCALE, body)
    }
}
