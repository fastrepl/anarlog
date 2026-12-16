use gpui::{Context, MouseButton, Render, SharedString, Window, canvas, div, prelude::*, px};

use super::{
    navigation::Route,
    shell::{
        GoBack, GoForward, KEY_CONTEXT, Navigate, OpenPicker, StartMeeting, ToggleChat,
        ToggleSidebar, WorkspaceAction, WorkspaceView,
    },
};
use crate::chat::state::ChatEvent;
use crate::native_events::{NewNote, Settings};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{monospace_font, radius, system_font, theme};

const HOME_COLUMN_WIDTH: f32 = 640.;

impl WorkspaceView {
    fn empty_action(
        id: &'static str,
        label: crate::i18n::LocalizedText,
        keys: &'static str,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = theme(window);
        let modifier = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl"
        };
        // Shipping's `--kbd-shadow-*` tokens, light and dark.
        let (outer, inset, outer_hover) = if crate::ui::theme::is_dark(window) {
            (0.35, 0.08, 0.5)
        } else {
            (0.1, 0.8, 0.15)
        };
        let kbd_shadow = |offset: f32, outer: f32| {
            vec![
                gpui::BoxShadow::new(px(0.), px(offset), gpui::black().opacity(outer)),
                gpui::BoxShadow {
                    inset: true,
                    ..gpui::BoxShadow::new(px(0.), px(1.), gpui::white().opacity(inset))
                },
            ]
        };
        let group = SharedString::from(format!("empty-action:{id}"));
        div()
            .id(id)
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .aria_keyshortcuts(format!("{modifier} {keys}"))
            .group(group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap_8()
            .px_4()
            .py_2()
            .rounded(radius::FULL)
            .text_sm()
            .line_height(px(20.))
            .text_color(colors.foreground)
            .cursor_pointer()
            .hover(|style| style.bg(colors.accent))
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
            .child(label.text)
            .child(
                div()
                    .id("keys")
                    .relative()
                    .h(px(20.))
                    .min_w(px(20.))
                    .px_1()
                    .rounded(radius::SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.muted)
                    .text_color(colors.muted_foreground)
                    .font_family(monospace_font(cx))
                    .text_xs()
                    .line_height(px(12.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .shadow(kbd_shadow(1., outer))
                    // The key lifts while its row is hovered and presses in while clicked.
                    .group_hover(group.clone(), move |style| {
                        style.top(px(-2.)).shadow(kbd_shadow(2., outer_hover))
                    })
                    .group_active(group, |style| style.top(px(2.)).shadow(vec![]))
                    .child(format!("{modifier} {keys}")),
            )
    }
}

impl WorkspaceView {
    /// Home: the timeline in a centred column, or the keyboard shortcuts while the library has
    /// no notes or events.
    fn home(&mut self, in_title_bar: bool, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let column = div().size_full().flex().justify_center();
        if !self.home_shows_timeline(cx) {
            let header = div()
                .absolute()
                .top_0()
                .w_full()
                .max_w(px(HOME_COLUMN_WIDTH))
                .px_2()
                .h(self.library.read(cx).header_height())
                .child(self.library.clone());
            return column.items_center().child(header).child(
                div()
                    .min_w(px(280.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Self::empty_action(
                        "New Note",
                        crate::i18n::t_resolved("New Note", cx),
                        "N",
                        |this, cx| this.create(false, cx),
                        window,
                        cx,
                    ))
                    .child(Self::empty_action(
                        "Start Recording",
                        crate::i18n::t_resolved("Start Recording", cx),
                        "⇧ N",
                        |this, cx| this.create(true, cx),
                        window,
                        cx,
                    ))
                    .child(div().my_1().h(px(1.)).bg(colors.accent))
                    .child(Self::empty_action(
                        "Settings",
                        crate::i18n::t_resolved("Settings", cx),
                        ",",
                        |this, cx| this.navigate(Navigate::Open(Route::settings("app"), false), cx),
                        window,
                        cx,
                    )),
            );
        }
        column.child(
            div()
                .w_full()
                .max_w(px(HOME_COLUMN_WIDTH))
                .h_full()
                .flex()
                .flex_col()
                .when(!in_title_bar, |column| column.pt_2())
                // Keeps the Upcoming card off the surface's edges in a narrow window.
                .px_2()
                // The notes end above the floating chat bar, fading out there instead of
                // running under it.
                .pb(px(crate::chat::home_inset(&self.chat, cx)))
                .children(self.star_prompt_card(window, cx))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        // The surface clears the selection only for clicks outside the
                        // timeline, so ⌘- and ⇧-clicks on rows still add to it.
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(self.library.clone()),
                ),
        )
    }

    fn home_in_title_bar(&self, chat_width: f32, window: &Window, cx: &Context<Self>) -> bool {
        if !cfg!(target_os = "macos") || self.shows_star_prompt() {
            return false;
        }
        if self.sidebar.expanded {
            return true;
        }
        let surface = window.viewport_size().width - px(chat_width);
        let column = ((surface - px(HOME_COLUMN_WIDTH)) / 2.).max(px(0.)) + px(8.);
        let controls =
            crate::zoom::window_controls_gutter(cx) + px(super::sidebar::CHROME_BUTTON_SIZE + 8.);
        column >= controls
    }

    /// Home shows the timeline unless the library is empty.
    pub(super) fn home_shows_timeline(&self, cx: &gpui::App) -> bool {
        self.page.is_none() || !self.library.read(cx).is_empty()
    }
}

impl WorkspaceView {
    /// Shipping's `DestructiveConfirmationDialog` for deleting a multi-selection.
    fn delete_confirmation(
        &self,
        count: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use super::resource_list::{dialog_button, glass_dialog};
        let colors = theme(window);
        let (title, title_locale) = if count == 1 {
            let resolved = crate::i18n::t_resolved("Delete 1 selected note?", cx);
            (resolved.text.to_owned(), resolved.locale)
        } else {
            let count = count.to_string();
            crate::i18n::tf_resolved(
                "Delete {pendingDeleteCount} selected notes?",
                &[("pendingDeleteCount", count.as_str())],
                cx,
            )
        };
        let description = crate::i18n::t_resolved("You can undo this action for a short time.", cx);
        let cancel = crate::i18n::t_resolved("Cancel", cx);
        let delete = crate::i18n::t_resolved("Delete", cx);
        crate::i18n::locale_scope(
            "delete-confirmation-locale",
            title_locale,
            glass_dialog(colors)
                .a11y_dialog(title.clone())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_delete_confirmation(cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .text_center()
                        .text_size(px(13.))
                        .child(
                            div()
                                .line_height(px(20.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .id("delete-description")
                                .a11y_text(description.text)
                                .a11y_language(description.locale)
                                .w_full()
                                .line_height(px(17.7))
                                .child(description.text),
                        ),
                )
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap_2()
                        .child(
                            dialog_button("dialog-cancel", cancel.text, false, colors)
                                .a11y_language(cancel.locale)
                                .on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.close_delete_confirmation(cx)
                                    }),
                                ),
                        )
                        .child(
                            dialog_button("dialog-confirm", delete.text, true, colors)
                                .a11y_language(delete.locale)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.confirm_delete_selected(cx)),
                                ),
                        ),
                ),
        )
        .into_any_element()
    }
}
impl WorkspaceView {
    fn edit_review(
        &mut self,
        id: std::sync::Arc<str>,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<super::edit_review::EditReview> {
        if let Some(review) = self
            .edit_review
            .as_ref()
            .filter(|review| review.read(cx).id == id)
        {
            return review.clone();
        }
        let (runtime, workspace) = (self.runtime.clone(), cx.weak_entity());
        let review = cx.new(|cx| super::edit_review::EditReview::new(id, runtime, workspace, cx));
        self.edit_review = Some(review.clone());
        review
    }
}
impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.page.is_some() {
            crate::startup_timing::mark_after_frame(window, "ready_frame");
        }
        let colors = theme(window);
        let route = self
            .navigation
            .current()
            .map(|tab| tab.route.clone())
            .unwrap_or(Route::Home);
        let layout_route = route.clone();
        let layout_sidebar = self.sidebar.clone();
        let chat_width = crate::chat::reserved_width(&self.chat, window, cx);
        let entity = cx.entity().downgrade();
        let resource_nav = match route {
            Route::Templates => Some(
                self.templates
                    .update(cx, |templates, cx| templates.render_nav(window, cx)),
            ),
            Route::Folders => Some(
                self.folders
                    .update(cx, |folders, cx| folders.render_nav(window, cx)),
            ),
            Route::Automations => Some(
                self.automations
                    .update(cx, |automations, cx| automations.render_nav(window, cx)),
            ),
            _ => None,
        };
        let contacts = self.contacts.clone().filter(|_| route.contacts());
        // Shipping keeps the chrome row clear of the traffic lights at any zoom.
        let sidebar_width = self
            .sidebar
            .width()
            .max(f32::from(crate::zoom::sidebar_min_width(cx)));
        let sidebar = if route == Route::Calendar {
            div()
                .w(px(sidebar_width))
                .h_full()
                .flex_shrink_0()
                .child(self.calendar_sidebar.clone())
        } else if let Some(nav) = resource_nav {
            // Shipping's custom sidebars end in a 4px gutter (`pr-1`); the row gap supplies it.
            div()
                .w(px(sidebar_width - 4.))
                .h_full()
                .flex_shrink_0()
                .child(nav)
        } else if let Some(contacts) = &contacts {
            let list = contacts.read(cx).list();
            list.update(cx, |list, cx| list.set_width(sidebar_width, cx));
            div()
                .w(px(sidebar_width))
                .h_full()
                .flex_shrink_0()
                .child(list)
        } else {
            div()
                .w(px(sidebar_width))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                // The sidebar starts after the workspace's 4px left padding.
                .children(self.top_row(true, px(4.), window, cx))
                .when(self.sidebar.expanded, |sidebar| {
                    sidebar.child(self.navigation(&route, window, cx))
                })
        };
        let header_in_title_bar = self.route_content.is_none()
            && match &route {
                Route::Session(_) | Route::Changelog => true,
                Route::Folder(_) => self.folders.read(cx).in_title_bar(),
                _ => false,
            };
        let top_row = self
            .top_row(!self.sidebar.expanded, px(0.), window, cx)
            .filter(|_| !header_in_title_bar);
        let home_in_title_bar = route == Route::Home
            && self.route_content.is_none()
            && contacts.is_none()
            && self.home_in_title_bar(chat_width, window, cx);
        if route == Route::Home {
            let title_row = home_in_title_bar.then(|| crate::zoom::title_bar_height(cx));
            self.library
                .update(cx, |library, cx| library.set_title_row(title_row, cx));
        }
        let (top_row, title_row_over) = if home_in_title_bar {
            (None, top_row)
        } else {
            (top_row, None)
        };
        // The dock leads with New on Home and the task page, recording when another app is on the
        // microphone, and with the open note's Record on its page.
        let dock_button = if matches!(route, Route::Session(_)) {
            self.note
                .update(cx, |note, cx| note.dock_record(window, cx))
        } else {
            let label = crate::i18n::t_resolved("New Note", cx);
            let label = if label.locale == crate::i18n::SOURCE_LOCALE {
                crate::i18n::LocalizedText::english("New")
            } else {
                label
            };
            let on_mic =
                crate::meeting::automation::MeetingAutomation::global(cx).and_then(|automation| {
                    let automation = automation.read(cx);
                    automation
                        .app_on_mic()
                        .map(crate::meeting::automation::apps::display_name)
                });
            Some(
                crate::chat::dock_button(
                    "chat-new-note",
                    label,
                    false,
                    true,
                    on_mic.as_deref(),
                    window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.create_from_dock(cx))),
            )
        };
        let surface = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.library
                        .update(cx, |library, cx| library.clear_selection(cx));
                }),
            )
            .overflow_hidden()
            .bg(colors.card)
            // Shipping's "left" surface chrome: left border only.
            .when(self.sidebar.expanded, |surface| {
                surface.border_l_1().border_color(colors.border)
            })
            .children(top_row)
            .children(title_row_over.map(|row| row.absolute().top_0().left_0().right_0()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .when_some(
                        self.route_content
                            .as_ref()
                            .filter(|(target, _)| target == &route)
                            .map(|(_, view)| view.clone()),
                        |view, content| view.child(content),
                    )
                    .when(self.route_content.is_none(), |view| match &route {
                        _ if contacts.is_some() => view.child(contacts.clone().unwrap()),
                        Route::Session(_) => view.child(self.note.clone()),
                        Route::Calendar => view.child(self.calendar.clone()),
                        Route::Templates => view.child(self.templates.clone()),
                        Route::Folders | Route::Folder(_) => view.child(self.folders.clone()),
                        Route::Automations => view.child(self.automations.clone()),
                        // Shipping renders nothing for a daily summary tab.
                        Route::DailySummary(_) => view,
                        Route::Edit(id) => view.child(self.edit_review(id.clone(), cx)),
                        Route::Changelog => view.child(self.changelog(window, cx)),
                        Route::Home => view.child(self.home(home_in_title_bar, window, cx)),
                        Route::Settings(_) => match self.native_startup.clone() {
                            Some(Err(error)) => {
                                // Retry is the page's only action, so keyboard users land on it.
                                if self.focus.is_focused(window) {
                                    self.startup_retry.focus(window, cx);
                                }
                                let message = format!("Native services failed to start: {error}");
                                let retry = crate::i18n::t_resolved("Retry", cx);
                                view.child(
                                    div()
                                        .p_6()
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .gap_3()
                                        .text_sm()
                                        .child(
                                            div()
                                                .id("native-startup-error")
                                                .a11y_status(message.clone(), true)
                                                .text_color(colors.destructive)
                                                .child(message),
                                        )
                                        .child(
                                            div()
                                                .text_color(colors.muted_foreground)
                                                .child("Retry restarts Anarlog."),
                                        )
                                        .child(
                                            div()
                                                .id("native-startup-retry")
                                                .debug_selector(|| "native-startup-retry".into())
                                                .track_focus(&self.startup_retry)
                                                .a11y_button(retry.text)
                                                .a11y_language(retry.locale)
                                                .h(px(32.))
                                                .px_4()
                                                .flex()
                                                .items_center()
                                                .rounded(radius::FULL)
                                                .border_1()
                                                .border_color(
                                                    if self.startup_retry.is_focused(window) {
                                                        colors.ring
                                                    } else {
                                                        colors.border
                                                    },
                                                )
                                                .text_color(colors.foreground)
                                                .cursor_pointer()
                                                .hover(|style| style.bg(colors.accent))
                                                .child(retry.text)
                                                .on_click(cx.listener(|_, _, _, cx| {
                                                    cx.emit(WorkspaceAction::RetryStartup)
                                                })),
                                        ),
                                )
                            }
                            _ => view.child(
                                div()
                                    .p_6()
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child("Loading settings…"),
                            ),
                        },
                        _ => view.child(div().p_6().text_sm().child(format!(
                            "{} content has not been connected to the workspace.",
                            route.localized_label(cx).text
                        ))),
                    }),
            )
            .children(crate::chat::overlay(
                &self.chat,
                &route,
                dock_button,
                window,
                cx,
            ));
        div()
            .id("workspace")
            .size_full()
            .relative()
            .flex()
            .when(self.sidebar.expanded, |view| view.pl(px(4.)))
            .gap(px(4.))
            .overflow_hidden()
            .font_family(system_font(cx))
            .text_color(colors.foreground)
            .bg(colors.background)
            .track_focus(&self.focus)
            // Bound actions run before any key listener, so the delete confirmation and an input
            // block (a quit drain, paused writers) turn the shortcuts off instead of catching keys.
            .when(
                self.confirm_delete.is_none()
                    && !crate::ui::a11y::is_window_input_blocked(window, cx),
                |view| view.key_context(KEY_CONTEXT),
            )
            .on_action(cx.listener(|this, _: &NewNote, _, cx| this.create(false, cx)))
            .on_action(cx.listener(|this, _: &StartMeeting, _, cx| this.create(true, cx)))
            .on_action(cx.listener(|this, _: &OpenPicker, window, cx| this.show_picker(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleChat, window, cx| {
                this.chat
                    .update(cx, |chat, cx| chat.event(ChatEvent::Toggle, window, cx))
            }))
            .on_action(cx.listener(|this, _: &Settings, _, cx| {
                this.navigate(Navigate::Open(Route::settings("app"), false), cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(
                cx.listener(|this, _: &GoBack, _, cx| this.navigate(Navigate::History(false), cx)),
            )
            .on_action(
                cx.listener(|this, _: &GoForward, _, cx| {
                    this.navigate(Navigate::History(true), cx)
                }),
            )
            .capture_key_down(cx.listener(Self::shortcuts))
            .on_key_down(cx.listener(Self::dismiss_overlay))
            .on_key_down(cx.listener(Self::tab_through_star_prompt))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    this.resizing = false;
                } else if this.resizing {
                    this.sidebar.resize(f32::from(event.position.x) - 4.);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resizing = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.resizing = false),
            )
            .when(self.sidebar.expanded, |view| {
                view.child(sidebar).when(self.sidebar.can_resize(), |view| {
                    view.child(
                        div()
                            .id("sidebar-resizer")
                            .absolute()
                            .left(px(sidebar_width + 4.))
                            .w(px(4.))
                            .h_full()
                            .cursor_col_resize()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.resizing = true;
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                })
            })
            // Outside the row gap, so the chat panel's border is the only line between it and
            // the note.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .child(surface)
                    .children(crate::chat::right_panel(&self.chat, window, cx)),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        // The chat right panel takes its width from the note surface.
                        let width = f32::from(bounds.size.width) - chat_width;
                        let mut sidebar = layout_sidebar.clone();
                        sidebar.layout(width, &layout_route);
                        if sidebar != layout_sidebar {
                            window.defer(cx, move |window, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    let route = this
                                        .navigation
                                        .current()
                                        .map(|tab| tab.route.clone())
                                        .unwrap_or(Route::Home);
                                    let old_width = this.sidebar.width();
                                    let was_expanded = this.sidebar.expanded;
                                    if let Some(expansion) = this.sidebar.layout(width, &route) {
                                        let mut size = window.viewport_size();
                                        size.width += px(expansion);
                                        window.resize(size);
                                    }
                                    if was_expanded != this.sidebar.expanded {
                                        this.resizing = false;
                                        cx.emit(WorkspaceAction::SidebarChanged);
                                    }
                                    if old_width != this.sidebar.width()
                                        || was_expanded != this.sidebar.expanded
                                    {
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when_some(
                self.confirm_delete.as_ref().map(|ids| ids.len()),
                |view, count| {
                    view.child(super::resource_list::modal(
                        window,
                        self.delete_confirmation(count, window, cx),
                    ))
                },
            )
            // Deferred so the dialog's backdrop also covers application toasts, like shipping's.
            .when(self.picker_open, |view| {
                view.child(gpui::deferred(self.picker.clone()))
            })
    }
}
