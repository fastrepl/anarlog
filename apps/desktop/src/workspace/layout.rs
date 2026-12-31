use gpui::{Context, MouseButton, Pixels, Render, SharedString, Window, div, prelude::*, px};

use super::{
    library::LibraryView,
    navigation::Route,
    page_width::SidebarSlide,
    shell::{
        GoBack, GoForward, KEY_CONTEXT, Navigate, OpenPicker, ToggleChat, ToggleSidebar,
        WorkspaceAction, WorkspaceView,
    },
};
use crate::application::{STARTUP_FAILED_TOAST, toasts};
use crate::chat::state::ChatEvent;
use crate::native_events::{NewRecording, Settings};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{monospace_font, radius, system_font, theme};

const HOME_COLUMN_WIDTH: f32 = 640.;
const SIDEBAR_GAP: f32 = 4.;
const PAGE_DIVIDER: f32 = 1.;
const NAVIGATION_COLUMN_WIDTH: f32 = 225.;

pub(super) fn sidebar_column_width(cx: &gpui::App) -> f32 {
    f32::from(crate::zoom::sidebar_min_width(cx)) + 2. * SIDEBAR_GAP + PAGE_DIVIDER
}

pub(crate) fn navigation_column_width(cx: &gpui::App) -> f32 {
    sidebar_column_width(cx).max(NAVIGATION_COLUMN_WIDTH)
}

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
                    .group_hover(group.clone(), move |style| {
                        style.top(px(-2.)).shadow(kbd_shadow(2., outer_hover))
                    })
                    .group_active(group, |style| style.top(px(2.)).shadow(vec![]))
                    .child(format!("{modifier} {keys}")),
            )
    }
}

impl WorkspaceView {
    fn startup_retry_button(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let retry = crate::i18n::t_resolved("Retry", cx);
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
            .border_color(if self.startup_retry.is_focused(window) {
                colors.ring
            } else {
                colors.border
            })
            .text_color(colors.foreground)
            .cursor_pointer()
            .hover(|style| style.bg(colors.accent))
            .child(retry.text)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceAction::RetryStartup)))
    }

    fn library_failure_notice(
        &self,
        (message, locale): (String, &'static str),
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = theme(window);
        div()
            .relative()
            .w_full()
            .max_w(px(400.))
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .text_sm()
            .child(
                div()
                    .id("library-failure")
                    .track_focus(&self.library_failure_focus)
                    .a11y_status_language(message.clone(), true, locale)
                    .w_full()
                    .p_3()
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(if self.library_failure_focus.is_focused(window) {
                        colors.ring
                    } else {
                        gpui::transparent_black()
                    })
                    .text_center()
                    .text_color(colors.alert_foreground)
                    .child(message),
            )
            .child(self.startup_retry_button(window, cx))
            .child(toasts::stands_in_for(STARTUP_FAILED_TOAST))
    }

    fn home(&mut self, bottom_inset: Pixels, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let column = div().size_full().flex().justify_center();
        let timeline = self.home_shows_timeline(cx);
        let card = timeline
            .then(|| self.star_prompt_card(window, cx))
            .flatten();
        self.library.update(cx, |library, _| {
            library.set_banner(card);
            library.set_bottom_inset(bottom_inset);
        });
        if !timeline {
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
                        "Start Recording",
                        crate::i18n::t_resolved("Start Recording", cx),
                        "N",
                        Self::new_recording,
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
        column
            .relative()
            .child(
                div()
                    .w_full()
                    .max_w(px(HOME_COLUMN_WIDTH))
                    .h_full()
                    .flex()
                    .flex_col()
                    .px_2()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(self.library.clone()),
                    ),
            )
            .child(LibraryView::marquee_layer(self.library.clone(), cx))
            .when_some(self.library_failure(cx), |view, failure| {
                view.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.library_failure_notice(failure, window, cx)),
                )
            })
    }

    fn home_title_inset(beside: f32, chat_width: f32, window: &Window, cx: &gpui::App) -> Pixels {
        let surface = window.viewport_size().width - px(beside + chat_width);
        let column = ((surface - px(HOME_COLUMN_WIDTH)) / 2.).max(px(0.)) + px(8.);
        let controls =
            crate::zoom::window_controls_gutter(cx) + px(super::sidebar::CHROME_BUTTON_SIZE + 8.);
        (controls - px(beside) - column).max(px(0.))
    }

    pub(super) fn home_shows_timeline(&self, cx: &gpui::App) -> bool {
        self.page.is_none() || !self.library.read(cx).is_empty()
    }
}

impl WorkspaceView {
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
                                .font(crate::ui::theme::heading_font())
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
        let expanded = self.sidebar_expanded();
        let slide = if route == Route::Home {
            self.slide_sidebar(window, cx)
        } else {
            None
        };
        let sliding = slide.is_some();
        let SidebarSlide { shown, spare } = slide.unwrap_or(SidebarSlide {
            shown: f32::from(expanded),
            spare: 0.,
        });
        let column = expanded || sliding;
        let folders_column = column && !route.custom_sidebar();
        if !(folders_column && expanded) && self.sidebar_focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        if self.calendar_covered(window, cx) && self.calendar.read(cx).header_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        let full_column_width = if route.custom_sidebar() {
            sidebar_column_width(cx)
        } else {
            navigation_column_width(cx)
        };
        let sidebar_width = full_column_width - 2. * SIDEBAR_GAP - PAGE_DIVIDER;
        let column_width = if column { full_column_width } else { 0. };
        let column_shown = column_width * shown;
        self.chat.update(cx, |chat, _| {
            chat.set_sidebar_width(column_width, column_shown)
        });
        let chat_width = crate::chat::reserved_width(&self.chat, window, cx);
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
        let sidebar = if !column {
            None
        } else if route == Route::Calendar {
            Some(
                div()
                    .w(px(sidebar_width))
                    .h_full()
                    .flex_shrink_0()
                    .child(self.calendar_sidebar.clone()),
            )
        } else if let Some(nav) = resource_nav {
            Some(
                div()
                    .w(px(sidebar_width - SIDEBAR_GAP))
                    .h_full()
                    .flex_shrink_0()
                    .child(nav),
            )
        } else if let Some(contacts) = &contacts {
            let list = contacts.read(cx).list();
            list.update(cx, |list, cx| list.set_width(sidebar_width, cx));
            Some(
                div()
                    .w(px(sidebar_width))
                    .h_full()
                    .flex_shrink_0()
                    .child(list),
            )
        } else {
            let nav = self
                .library_nav(&route, window, cx)
                .w(px(sidebar_width))
                .h_full()
                .flex_shrink_0();
            Some(if sliding {
                div()
                    .relative()
                    .w(px((column_shown - PAGE_DIVIDER).max(0.)))
                    .h_full()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(
                        nav.absolute()
                            .top_0()
                            .left(px(SIDEBAR_GAP))
                            .opacity(shown * shown),
                    )
                    .when(!expanded, |sidebar| {
                        sidebar.child(div().absolute().inset_0().occlude())
                    })
            } else {
                nav
            })
        };
        let header_in_title_bar = self.route_content.is_none()
            && match &route {
                Route::Session(_) | Route::Changelog => true,
                Route::Folder(_) => self.folders.read(cx).in_title_bar(),
                _ => false,
            };
        let top_row = self
            .top_row(!column, px(0.), window, cx)
            .filter(|_| !header_in_title_bar);
        let home_in_title_bar =
            route == Route::Home && self.route_content.is_none() && contacts.is_none();
        if route == Route::Home {
            let title_row = home_in_title_bar.then(|| {
                (
                    crate::zoom::title_bar_height(cx),
                    Self::home_title_inset(column_shown, chat_width + spare, window, cx),
                )
            });
            self.library
                .update(cx, |library, cx| library.set_title_row(title_row, cx));
        }
        let (top_row, title_row_under, title_controls) = if home_in_title_bar {
            let controls = (!column || sliding).then(|| {
                div()
                    .absolute()
                    .top_0()
                    .left(crate::zoom::window_controls_gutter(cx))
                    .h(crate::zoom::title_bar_height(cx))
                    .flex()
                    .items_center()
                    .child(self.toolbar_leading(window, cx).block_mouse_except_scroll())
            });
            (None, self.top_row(false, px(0.), window, cx), controls)
        } else {
            (top_row, None, None)
        };
        let (title_controls, sliding_controls) = if sliding {
            (None, title_controls)
        } else {
            (title_controls, None)
        };
        let on_note = matches!(route, Route::Session(_));
        let note_dock = on_note && crate::chat::dock_shown(&self.chat, window, cx);
        let note_dock = self
            .note
            .update(cx, |note, cx| note.dock(note_dock, window, cx));
        let (dock_button, live_transcript) = if on_note {
            note_dock
        } else if self.recording.iter().any(|id| !self.undo_offered(id)) {
            (None, None)
        } else {
            let label = crate::i18n::t_resolved("Record", cx);
            let shortcut = super::shortcut_hint(&NewRecording, window);
            let on_mic =
                crate::meeting::automation::MeetingAutomation::global(cx).and_then(|automation| {
                    let automation = automation.read(cx);
                    automation
                        .app_on_mic()
                        .map(crate::meeting::automation::apps::display_name)
                });
            let enabled = !self.is_creating();
            let button = crate::chat::dock_button(
                "chat-new-note",
                label,
                None,
                enabled,
                on_mic.as_deref(),
                shortcut,
                window,
                cx,
            )
            .when(enabled, |button| {
                button.on_click(cx.listener(|this, _, _, cx| this.new_recording(cx)))
            });
            (Some(button), None)
        };
        let overlay = crate::chat::overlay(
            &self.chat,
            &route,
            dock_button,
            live_transcript,
            super::shortcut_hint(&ToggleChat, window),
            window,
            cx,
        );
        let home_inset = px(if overlay.is_some() {
            crate::chat::HOME_INSET
        } else {
            0.
        });
        let folder_dialog = (!matches!(route, Route::Folders | Route::Folder(_)))
            .then(|| {
                self.folders
                    .update(cx, |folders, cx| folders.dialog_overlay(window, cx))
            })
            .flatten();
        if matches!(route, Route::Session(_)) {
            let inset = crate::chat::overlay_inset(&self.chat, &overlay, window, cx);
            self.note
                .update(cx, |note, cx| note.set_bottom_inset(inset, cx));
        }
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
            .when(
                column && (!sliding || column_shown >= PAGE_DIVIDER),
                |surface| {
                    surface
                        .border_l(px(PAGE_DIVIDER))
                        .border_color(colors.border)
                },
            )
            .children(top_row)
            .children(title_row_under.map(|row| row.absolute().top_0().left_0().right_0()))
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
                        Route::DailySummary(_) => view,
                        Route::Edit(id) => view.child(self.edit_review(id.clone(), cx)),
                        Route::Changelog => view.child(self.changelog(window, cx)),
                        Route::Home => view.child(self.home(home_inset, window, cx)),
                        Route::Settings(_) => match self.native_startup.clone() {
                            Some(Err(error)) => {
                                if self.focus.is_focused(window) {
                                    self.startup_retry.focus(window, cx);
                                }
                                let (message, locale) =
                                    super::library_not_opened(&self.runtime, cx).unwrap_or_else(
                                        || {
                                            (
                                                format!("Native services failed to start: {error}"),
                                                crate::i18n::SOURCE_LOCALE,
                                            )
                                        },
                                    );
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
                                                .a11y_status_language(message.clone(), true, locale)
                                                .text_color(colors.alert_foreground)
                                                .child(message),
                                        )
                                        .child(
                                            div()
                                                .text_color(colors.muted_foreground)
                                                .child("Retry restarts Anarlog."),
                                        )
                                        .child(self.startup_retry_button(window, cx)),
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
            .children(title_controls)
            .children(overlay)
            .children(folder_dialog);
        div()
            .id("workspace")
            .size_full()
            .relative()
            .flex()
            .when(!sliding, |view| {
                view.gap(px(SIDEBAR_GAP))
                    .when(column, |view| view.pl(px(SIDEBAR_GAP)))
            })
            .overflow_hidden()
            .font_family(system_font(cx))
            .text_color(colors.foreground)
            .bg(colors.background)
            .track_focus(&self.focus)
            .when(
                self.confirm_delete.is_none()
                    && !self.editing_folder(cx)
                    && !crate::ui::a11y::is_window_input_blocked(window, cx),
                |view| view.key_context(KEY_CONTEXT),
            )
            .on_action(cx.listener(|this, _: &NewRecording, _, cx| this.new_recording(cx)))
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
            .on_key_down(cx.listener(Self::tab_into_list))
            .children(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .when(sliding, |page| page.pr(px(spare)).bg(colors.card))
                    .child(surface)
                    .children(crate::chat::right_panel(&self.chat, window, cx)),
            )
            .children(sliding_controls)
            .when_some(
                self.confirm_delete.as_ref().map(|ids| ids.len()),
                |view, count| {
                    view.child(super::resource_list::modal(
                        window,
                        self.delete_confirmation(count, window, cx),
                    ))
                },
            )
            .when(self.picker_open, |view| {
                view.child(gpui::deferred(self.picker.clone()))
            })
    }
}
