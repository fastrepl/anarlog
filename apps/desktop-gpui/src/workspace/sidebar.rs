//! Sidebar chrome ported from `main/sidebar-timeline-chrome.tsx` and
//! `sidebar/note-filter-menu.tsx`: the timeline header row (toggle, search and the sort menu),
//! the Home / Start recording / New note / Chat entries above the timeline, the Settings entry
//! at the bottom, and the toggle that stays visible while the sidebar is collapsed.

use gpui::{
    AnyElement, Context, KeyDownEvent, Window, anchored, deferred, div, prelude::*, px, svg,
};

use super::{
    navigation::Route,
    shell::{Navigate, WorkspaceView},
    timeline::{Grouping, Ordering, View},
};
use crate::chat::state::ChatEvent;
use crate::contracts::{MeetingIntent, WorkspaceEvent};
use crate::i18n::LocalizedText;
use crate::ui::a11y::Accessible;
use crate::ui::theme::{Theme, radius, theme};

const MENU_WIDTH: f32 = 224.;
const SUBMENU_WIDTH: f32 = 176.;
const MENU_ITEM_HEIGHT: f32 = 32.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SortMenu {
    /// Highlighted row of the open menu (Grouping or Ordering); none until pointed at.
    row: Option<usize>,
    /// Whether that row's submenu is open.
    submenu: bool,
    /// The keyboard-highlighted submenu option; pointer-opened submenus start without one.
    option: Option<usize>,
}

impl SortMenu {
    fn options(row: usize) -> [(&'static str, &'static str); 2] {
        if row == 0 {
            [
                ("Date", "workspace/Calendar04Icon.svg"),
                ("Folder", "workspace/Folder01Icon.svg"),
            ]
        } else {
            [
                ("Newest", "workspace/SortDescendingIcon.svg"),
                ("Oldest", "workspace/SortByUp01Icon.svg"),
            ]
        }
    }

    fn selected(row: usize, view: View) -> usize {
        if row == 0 {
            usize::from(view.grouping == Grouping::Folder)
        } else {
            usize::from(view.ordering == Ordering::Oldest)
        }
    }

    fn apply(row: usize, option: usize, view: View) -> View {
        let mut view = view;
        if row == 0 {
            view.grouping = if option == 0 {
                Grouping::Date
            } else {
                Grouping::Folder
            };
        } else {
            view.ordering = if option == 0 {
                Ordering::Newest
            } else {
                Ordering::Oldest
            };
        }
        view
    }

    /// Keyboard navigation; returns the view to apply when an option is chosen, or `None` with
    /// `self` set to `None` when the menu should close.
    fn key(menu: &mut Option<Self>, key: &str, view: View) -> Option<View> {
        let state = menu.as_mut()?;
        let submenu = state.submenu.then_some(state.option);
        match (key, submenu, state.row) {
            ("escape", None, _) | ("tab", _, _) => *menu = None,
            ("escape" | "left", Some(_), _) => {
                state.submenu = false;
                state.option = None;
            }
            ("up" | "down", None, row) => state.row = Some(row.map_or(0, |row| 1 - row)),
            ("up" | "down", Some(option), _) => {
                state.option = Some(option.map_or(0, |option| 1 - option))
            }
            ("right" | "enter" | "space", None, Some(row)) => {
                state.submenu = true;
                state.option = Some(Self::selected(row, view));
            }
            ("enter" | "space", Some(Some(option)), Some(row)) => {
                let view = Self::apply(row, option, view);
                *menu = None;
                return Some(view);
            }
            _ => {}
        }
        None
    }
}

fn chrome_button(
    id: &'static str,
    icon: &'static str,
    icon_size: f32,
    active: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    let color = if active {
        colors.foreground
    } else {
        colors.muted_foreground
    };
    div()
        .id(id)
        .group(id)
        .relative()
        .size(px(28.))
        .rounded(radius::FULL)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent))
        .child(
            svg()
                .path(icon)
                .size(px(icon_size))
                .text_color(color)
                .group_hover(id, |style| style.text_color(colors.foreground)),
        )
}

/// A sidebar entry (icon and label) sized like the timeline's rows.
fn nav_item(
    id: &'static str,
    icon: &'static str,
    label: LocalizedText,
    active: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .group(id)
        .a11y_button(label.text)
        .a11y_language(label.locale)
        .w_full()
        .h(px(32.))
        .px_3()
        .rounded(radius::MD)
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .line_height(px(20.))
        .text_color(colors.foreground)
        .cursor_pointer()
        .when(active, |item| item.bg(colors.accent))
        .when(!active, |item| {
            item.hover(|style| style.bg(colors.accent.opacity(0.5)))
        })
        .child(
            svg()
                .path(icon)
                .size(px(16.))
                .flex_shrink_0()
                .text_color(if active {
                    colors.foreground
                } else {
                    colors.muted_foreground
                })
                .group_hover(id, |style| style.text_color(colors.foreground)),
        )
        .child(div().flex_1().min_w_0().truncate().child(label.text))
}

fn menu_item(
    id: impl Into<gpui::ElementId>,
    highlighted: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(MENU_ITEM_HEIGHT))
        .px_3()
        .rounded(radius::FULL)
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .line_height(px(20.))
        .text_color(colors.popover_foreground)
        .cursor_pointer()
        .when(highlighted, |view| view.bg(colors.accent))
        .hover(|style| style.bg(colors.accent))
}

/// The shipping `AppFloatingPanel` inside its chrome ring.
pub(super) fn floating_panel(width: f32, colors: Theme) -> gpui::Div {
    div()
        .w(px(width))
        .p(px(2.))
        .rounded(radius::XL)
        .border_1()
        .border_color(colors.app_floating_border)
        .bg(colors.app_floating_chrome)
        .shadow_lg()
}

pub(super) fn floating_panel_body(colors: Theme) -> gpui::Div {
    div()
        .p(px(6.))
        .rounded(radius::LG)
        .border_1()
        .border_color(colors.app_floating_border)
        .bg(colors.app_floating_panel)
        .flex()
        .flex_col()
}

impl WorkspaceView {
    pub(super) fn sidebar_header(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let view = self.library.read(cx).view();
        let filtered = view != View::default();
        let hide_sidebar = crate::i18n::t_resolved("Hide sidebar", cx);
        let search = crate::i18n::t_resolved("Search", cx);
        let sort_notes = crate::i18n::t_resolved("Sort notes", cx);
        div()
            .min_h(px(36.))
            .flex_shrink_0()
            .pt(crate::zoom::window_controls_top(cx))
            .pl(crate::zoom::window_controls_gutter(cx))
            .pr_1()
            .flex()
            .items_start()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        chrome_button(
                            "hide-sidebar",
                            "workspace/SidebarLeftIcon.svg",
                            16.,
                            false,
                            colors,
                        )
                        .a11y_button(hide_sidebar.text)
                        .a11y_language(hide_sidebar.locale)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    )
                    .child(
                        chrome_button("open-picker", "Search01Icon.svg", 15., false, colors)
                            .a11y_button(search.text)
                            .a11y_language(search.locale)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_picker(window, cx)),
                            ),
                    )
                    .child(
                        chrome_button(
                            "sort-notes",
                            if filtered {
                                "workspace/FilterIconFilled.svg"
                            } else {
                                "workspace/FilterIcon.svg"
                            },
                            15.,
                            filtered,
                            colors,
                        )
                        .a11y_button(sort_notes.text)
                        .a11y_language(sort_notes.locale)
                        .aria_expanded(self.sort_menu.is_some())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sort_menu = match this.sort_menu {
                                Some(_) => None,
                                None => Some(SortMenu::default()),
                            };
                            cx.notify();
                        }))
                        .when_some(self.sort_menu, |button, menu| {
                            button.child(
                                div().absolute().top(px(32.)).left_0().child(deferred(
                                    anchored()
                                        .snap_to_window()
                                        .child(self.sort_menu(menu, view, colors, cx)),
                                )),
                            )
                        }),
                    ),
            )
    }

    /// The Home / Start recording / New note / Chat entries above the timeline.
    pub(super) fn sidebar_nav(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let home = self.current_route() == Route::Empty;
        let chat = self.chat.read(cx).is_open();
        let new_note = crate::i18n::t_resolved("New Note", cx);
        let new_note = if new_note.locale == crate::i18n::SOURCE_LOCALE {
            LocalizedText {
                text: "New note",
                ..new_note
            }
        } else {
            new_note
        };
        let new_note_keys = if cfg!(target_os = "macos") {
            "⌘N"
        } else {
            "Ctrl N"
        };
        let record = if self.recording.is_empty() {
            nav_item(
                "sidebar-record",
                "editor/Mic01Icon.svg",
                crate::i18n::t_resolved("Start recording", cx),
                false,
                colors,
            )
            .on_click(cx.listener(|this, _, _, cx| this.create(true, cx)))
        } else {
            nav_item(
                "sidebar-record",
                "meeting/SquareIcon.svg",
                crate::i18n::t_resolved("Stop recording", cx),
                false,
                colors,
            )
            .on_click(
                cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Stop))),
            )
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            // Separates the entries from the timeline's first date heading.
            .pb_4()
            .child(
                nav_item(
                    "sidebar-home",
                    "catalog/House01Icon.svg",
                    crate::i18n::t_resolved("Home", cx),
                    home,
                    colors,
                )
                .on_click(cx.listener(|this, _, _, cx| this.go_home(cx))),
            )
            .child(record)
            .child(
                nav_item("new-note", "NoteEditIcon.svg", new_note, false, colors)
                    .aria_keyshortcuts(new_note_keys)
                    .on_click(cx.listener(|this, _, _, cx| this.create(false, cx)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(new_note_keys),
                    ),
            )
            .child(
                nav_item(
                    "sidebar-chat",
                    "chat/MessageCircleIcon.svg",
                    crate::i18n::t_resolved("Chat", cx),
                    chat,
                    colors,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    if !this.chat.read(cx).is_open() {
                        this.chat
                            .update(cx, |chat, cx| chat.event(ChatEvent::Open, window, cx));
                    }
                })),
            )
    }

    /// The Settings entry pinned to the bottom of the sidebar, the same page ⌘, opens.
    pub(super) fn sidebar_footer(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        div()
            .flex_shrink_0()
            .py_1()
            .border_t_1()
            .border_color(colors.border)
            .child(
                nav_item(
                    "sidebar-settings",
                    "catalog/Settings02Icon.svg",
                    crate::i18n::t_resolved("Settings", cx),
                    false,
                    colors,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.navigate(Navigate::Open(Route::settings("app"), false), cx)
                })),
            )
    }

    /// Shows the home tab, reusing an open one.
    fn go_home(&mut self, cx: &mut Context<Self>) {
        let open = self
            .navigation
            .tabs
            .iter()
            .find(|tab| tab.route == Route::Empty)
            .map(|tab| tab.slot);
        match open {
            Some(slot) => self.navigate(Navigate::Select(slot), cx),
            None => self.navigate(Navigate::Open(Route::Empty, false), cx),
        }
    }

    fn sort_menu(
        &self,
        menu: SortMenu,
        view: View,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sort_notes = crate::i18n::t_resolved("Sort notes", cx);
        let row = |index: usize, label_msgid: &'static str, cx: &mut Context<Self>| {
            let label = crate::i18n::t_resolved(label_msgid, cx);
            let value = crate::i18n::t_resolved(Self::sort_value(index, view), cx);
            let (a11y_label, a11y_locale) = if index == 0 {
                crate::i18n::tf_resolved(
                    "Grouping, {groupingLabel}",
                    &[("groupingLabel", value.text)],
                    cx,
                )
            } else {
                crate::i18n::tf_resolved(
                    "Ordering, {orderingLabel}",
                    &[("orderingLabel", value.text)],
                    cx,
                )
            };
            let open = move |this: &mut Self, cx: &mut Context<Self>| {
                if let Some(menu) = this.sort_menu.as_mut()
                    && (menu.row, menu.submenu) != (Some(index), true)
                {
                    *menu = SortMenu {
                        row: Some(index),
                        submenu: true,
                        option: None,
                    };
                    cx.notify();
                }
            };
            menu_item(("sort-row", index), menu.row == Some(index), colors)
                .a11y_menu_item(a11y_label)
                .a11y_language(a11y_locale)
                .aria_expanded(menu.row == Some(index) && menu.submenu)
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        open(this, cx);
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| open(this, cx)))
                .child(div().flex_1().child(label.text))
                .child(div().text_color(colors.muted_foreground).child(value.text))
                .child(
                    svg()
                        .path("workspace/ArrowRight01Icon.svg")
                        .size(px(16.))
                        .text_color(colors.popover_foreground),
                )
        };
        let grouping_row = row(0, "Grouping", cx);
        let ordering_row = row(1, "Ordering", cx);
        // Both panels sit in one row so a click in the submenu is not a click outside the menu.
        div()
            .id("sort-menu")
            .a11y_group(gpui::Role::Menu, sort_notes.text)
            .a11y_language(sort_notes.locale)
            .flex()
            .items_start()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.sort_menu = None;
                cx.notify();
            }))
            .child(
                floating_panel(MENU_WIDTH, colors).child(
                    floating_panel_body(colors)
                        .child(grouping_row)
                        .child(ordering_row),
                ),
            )
            .when_some(menu.row.filter(|_| menu.submenu), |root, row| {
                let selected = SortMenu::selected(row, view);
                let submenu_label =
                    crate::i18n::t_resolved(if row == 0 { "Grouping" } else { "Ordering" }, cx);
                root.child(
                    div()
                        .id("sort-submenu")
                        .a11y_group(gpui::Role::Menu, submenu_label.text)
                        .a11y_language(submenu_label.locale)
                        .ml(px(-9.))
                        .mt(px(9. + MENU_ITEM_HEIGHT * row as f32))
                        .child(floating_panel(SUBMENU_WIDTH, colors).child(
                            floating_panel_body(colors).children(
                                SortMenu::options(row).into_iter().enumerate().map(
                                    |(option, (label_msgid, icon))| {
                                        let label = crate::i18n::t_resolved(label_msgid, cx);
                                        menu_item(
                                            ("sort-option", option),
                                            menu.option == Some(option),
                                            colors,
                                        )
                                        .a11y_menu_radio(label.text, option == selected)
                                        .a11y_language(label.locale)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.choose_sort(row, option, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(icon)
                                                .size(px(16.))
                                                .flex_shrink_0()
                                                .text_color(colors.popover_foreground.opacity(0.7)),
                                        )
                                        .child(div().flex_1().child(label.text))
                                        .when(
                                            option == selected,
                                            |item| {
                                                item.child(
                                                    svg()
                                                        .path("workspace/CheckIcon.svg")
                                                        .size(px(16.))
                                                        .text_color(colors.popover_foreground),
                                                )
                                            },
                                        )
                                    },
                                ),
                            ),
                        )),
                )
            })
            .into_any_element()
    }

    fn sort_value(row: usize, view: View) -> &'static str {
        SortMenu::options(row)[SortMenu::selected(row, view)].0
    }

    fn choose_sort(&mut self, row: usize, option: usize, cx: &mut Context<Self>) {
        let view = SortMenu::apply(row, option, self.library.read(cx).view());
        self.sort_menu = None;
        self.set_timeline_view(view, cx);
        cx.notify();
    }

    /// Oldest-first orders the whole library, so the order is part of the library query.
    fn set_timeline_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.library
            .update(cx, |library, cx| library.set_view(view, cx));
        let oldest = view.ordering == Ordering::Oldest;
        if self.query.oldest != oldest {
            self.query.oldest = oldest;
            self.reload(cx);
        }
    }

    /// Routes keys to the open sort menu; returns whether the menu consumed them.
    pub(super) fn sort_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.sort_menu.is_none() {
            return false;
        }
        let view = self.library.read(cx).view();
        if let Some(view) = SortMenu::key(&mut self.sort_menu, event.keystroke.key.as_str(), view) {
            self.set_timeline_view(view, cx);
        }
        cx.notify();
        true
    }

    /// The sidebar toggle shown over the main surface while the sidebar is collapsed, with the
    /// shipping red dot when a meeting is about to start.
    pub(super) fn collapsed_sidebar_chrome(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = theme(window);
        let upcoming = self.library.read(cx).has_upcoming_meeting();
        let show_sidebar = crate::i18n::t_resolved("Show sidebar", cx);
        div()
            .absolute()
            .top_0()
            .left_1()
            .h(px(48.))
            .pt(crate::zoom::window_controls_top(cx))
            .pl(crate::zoom::window_controls_gutter(cx))
            .child(
                chrome_button(
                    "show-sidebar",
                    "workspace/ViewSidebarLeftIcon.svg",
                    16.,
                    false,
                    colors,
                )
                .a11y_button(show_sidebar.text)
                .a11y_language(show_sidebar.locale)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                .when(upcoming, |button| {
                    button.child(
                        div()
                            .absolute()
                            .top(px(2.))
                            .right(px(2.))
                            .size(px(10.))
                            .rounded(radius::FULL)
                            .bg(colors.background)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded(radius::FULL)
                                    .bg(gpui::rgb(0xfb2c36)),
                            ),
                    )
                }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_menu_keys_open_submenus_choose_options_and_close() {
        let view = View::default();
        let mut menu = Some(SortMenu::default());
        assert_eq!(SortMenu::key(&mut menu, "down", view), None);
        assert_eq!(menu.unwrap().row, Some(0));
        SortMenu::key(&mut menu, "down", view);
        assert_eq!(menu.unwrap().row, Some(1));
        SortMenu::key(&mut menu, "right", view);
        assert_eq!(
            menu.unwrap().option,
            Some(0),
            "opens on the current ordering"
        );
        SortMenu::key(&mut menu, "down", view);
        assert_eq!(
            SortMenu::key(&mut menu, "enter", view),
            Some(View {
                grouping: Grouping::Date,
                ordering: Ordering::Oldest,
            })
        );
        assert_eq!(menu, None);

        let mut menu = Some(SortMenu::default());
        SortMenu::key(&mut menu, "enter", view);
        assert!(!menu.unwrap().submenu, "nothing is highlighted yet");
        SortMenu::key(&mut menu, "down", view);
        SortMenu::key(&mut menu, "enter", view);
        assert!(menu.unwrap().submenu);
        SortMenu::key(&mut menu, "left", view);
        assert!(!menu.unwrap().submenu);
        SortMenu::key(&mut menu, "escape", view);
        assert_eq!(menu, None);
    }
}
