//! Sidebar chrome ported from `main/sidebar-timeline-chrome.tsx` and
//! `sidebar/note-filter-menu.tsx`: the top row's controls (the sidebar toggle or the way back to
//! Home at the start, search and new note at the end), Home's sort menu, and the navigation
//! sidebar.

use gpui::{
    AnyElement, Context, KeyDownEvent, SharedString, Transformation, Window, anchored, deferred,
    div, percentage, prelude::*, px, svg,
};

use super::{
    folders::{FolderNode, display_name, folder_tree},
    navigation::Route,
    shell::{Navigate, WorkspaceView},
    timeline::{Grouping, Ordering, View},
};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{Theme, radius, theme};

const MENU_WIDTH: f32 = 224.;
const SUBMENU_WIDTH: f32 = 176.;
const MENU_ITEM_HEIGHT: f32 = 32.;
/// Each level of subfolders indents by an icon's width.
const FOLDER_INDENT: f32 = 16.;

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

/// A navigation row: the active fill, or a hover fill, behind its icon and label.
fn nav_item(
    id: impl Into<gpui::ElementId>,
    active: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(28.))
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_size(px(13.))
        .line_height(px(20.))
        .text_color(if active {
            colors.foreground
        } else {
            colors.muted_foreground
        })
        .cursor_pointer()
        .when(active, |row| {
            row.bg(colors.sidebar_accent)
                .font_weight(crate::ui::theme::MEDIUM)
        })
        .when(!active, |row| {
            row.hover(|style| {
                style
                    .bg(colors.sidebar_accent.opacity(0.5))
                    .text_color(colors.foreground)
            })
        })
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
    /// The top row's leading controls: the sidebar toggle, then on a note page the way back to
    /// Home, which stands alone while the sidebar is hidden. Whichever shows while the sidebar is
    /// hidden carries the shipping red dot when a meeting is about to start.
    pub(crate) fn toolbar_leading(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let expanded = self.sidebar.expanded;
        let route = self.current_route();
        let back_home = route.note().then(|| {
            let home = crate::i18n::t_resolved("Home", cx);
            let icon = |path| {
                svg()
                    .path(path)
                    .flex_shrink_0()
                    .text_color(colors.muted_foreground)
                    .group_hover("back-home", |style| style.text_color(colors.foreground))
            };
            div()
                .id("back-home")
                .group("back-home")
                .relative()
                .h(px(28.))
                .px_2()
                .rounded(radius::FULL)
                .border_1()
                .border_color(colors.border)
                .flex()
                .items_center()
                .gap(px(2.))
                .cursor_pointer()
                .hover(|style| style.bg(colors.accent))
                .a11y_button(home.text)
                .a11y_language(home.locale)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.navigate(Navigate::Open(Route::Home, false), cx)
                }))
                .child(icon("workspace/ArrowLeft01Icon.svg").size(px(14.)))
                .child(icon("workspace/Home03Icon.svg").size(px(16.)))
        });
        // A custom sidebar can't be hidden, so its routes get no toggle.
        let toggle = if route.custom_sidebar() || !expanded && route.note() {
            None
        } else {
            let (id, icon, label) = if expanded {
                (
                    "hide-sidebar",
                    "workspace/SidebarLeftIcon.svg",
                    "Hide sidebar",
                )
            } else {
                (
                    "show-sidebar",
                    "workspace/ViewSidebarLeftIcon.svg",
                    "Show sidebar",
                )
            };
            let label = crate::i18n::t_resolved(label, cx);
            Some(
                chrome_button(id, icon, 16., false, colors)
                    .a11y_button(label.text)
                    .a11y_language(label.locale)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
        };
        let upcoming = !expanded && self.library.read(cx).has_upcoming_meeting();
        let controls = toggle.into_iter().chain(back_home);
        div()
            .flex()
            .items_center()
            .gap_1()
            .children(controls.map(|control| {
                control.when(upcoming, |control| {
                    control.child(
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
                })
            }))
    }

    /// The top row's trailing controls: search, then a new note at the end. While the sidebar
    /// is hidden, Home's sort button leaves the Folders label and leads them.
    pub(crate) fn toolbar_trailing(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let search = crate::i18n::t_resolved("Search", cx);
        let new_note = crate::i18n::t_resolved("New Note", cx);
        let new_note_label = if new_note.locale == crate::i18n::SOURCE_LOCALE {
            "New note"
        } else {
            new_note.text
        };
        div()
            .flex()
            .items_center()
            .when(!self.sidebar.expanded && self.shows_sort(cx), |row| {
                row.child(self.sort_button(false, window, cx))
            })
            .child(
                chrome_button("open-picker", "Search01Icon.svg", 15., false, colors)
                    .a11y_button(search.text)
                    .a11y_language(search.locale)
                    .on_click(cx.listener(|this, _, window, cx| this.show_picker(window, cx))),
            )
            .child(
                chrome_button("new-note", "PencilEdit01Icon.svg", 15., false, colors)
                    .a11y_button(new_note_label)
                    .a11y_language(new_note.locale)
                    .on_click(cx.listener(|this, _, _, cx| this.create(false, cx))),
            )
    }

    /// Home's sort button shows while Home lists the timeline.
    fn shows_sort(&self, cx: &gpui::App) -> bool {
        self.current_route() == Route::Home && self.home_shows_timeline(cx)
    }

    /// Whether the route keeps the top row, as every route with the navigation sidebar does.
    /// That includes Settings while native services start or after they failed to; custom
    /// sidebars carry their own header beside the window controls instead.
    pub(crate) fn has_toolbar(&self) -> bool {
        let route = self.current_route();
        matches!(route, Route::Settings(_)) || !route.custom_sidebar()
    }

    /// Home's sort and filter button. Beside the Folders label its menu hangs from the button's
    /// left corner and the submenu opens to the right; in the top row, at the window's right
    /// edge, the menu hangs from its right corner and the submenu opens to the left.
    pub(super) fn sort_button(
        &self,
        in_sidebar: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = theme(window);
        let view = self.library.read(cx).view();
        let filtered = view != View::default();
        let sort_notes = crate::i18n::t_resolved("Sort notes", cx);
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
            let anchor = div()
                .absolute()
                .top(px(32.))
                .when(in_sidebar, |anchor| anchor.left_0())
                .when(!in_sidebar, |anchor| anchor.right_0());
            button.child(
                anchor.child(deferred(
                    anchored()
                        .anchor(if in_sidebar {
                            gpui::Anchor::TopLeft
                        } else {
                            gpui::Anchor::TopRight
                        })
                        .snap_to_window()
                        .child(self.sort_menu(menu, view, in_sidebar, colors, cx)),
                )),
            )
        })
    }

    /// The navigation that replaces the timeline in the sidebar: destinations and the folders,
    /// which scroll, then Settings pinned to the bottom.
    pub(super) fn navigation(
        &self,
        route: &Route,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = theme(window);
        let label = crate::i18n::t_resolved("Workspace", cx);
        let rows = [
            ("nav-home", Route::Home, "Home", "workspace/Home03Icon.svg"),
            (
                "nav-calendar",
                Route::Calendar,
                "Calendar",
                "workspace/Calendar03Icon.svg",
            ),
            (
                "nav-templates",
                Route::Templates,
                "Templates",
                "workspace/FileTextIcon.svg",
            ),
            (
                "nav-contacts",
                Route::Contacts,
                "Contacts",
                "workspace/UsersIcon.svg",
            ),
        ];
        let folders = crate::i18n::t_resolved("Folders", cx);
        div()
            .id("navigation")
            .a11y_group(gpui::Role::Navigation, label.text)
            .a11y_language(label.locale)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("navigation-destinations")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows.into_iter().map(|(id, target, label, icon)| {
                        let active = route.same_resource(&target);
                        self.nav_row(id, label, icon, active, colors, cx)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.navigate(Navigate::Open(target.clone(), false), cx)
                            }))
                    }))
                    .child(
                        div()
                            .mt_3()
                            .h(px(24.))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .id("nav-folders")
                                    .a11y_row(folders.text, *route == Route::Folders)
                                    .a11y_language(folders.locale)
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .text_color(colors.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(colors.foreground))
                                    .child(folders.text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.navigate(Navigate::Open(Route::Folders, false), cx)
                                    })),
                            )
                            .when(self.shows_sort(cx), |header| {
                                header.child(self.sort_button(true, window, cx))
                            }),
                    )
                    .children(self.folder_rows(route, colors, cx)),
            )
            .child(
                div().flex_shrink_0().px_2().py_2().child(
                    self.nav_row(
                        "nav-settings",
                        "Settings",
                        "product/Settings02Icon.svg",
                        matches!(route, Route::Settings(_)),
                        colors,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.navigate(Navigate::Open(Route::settings("app"), false), cx)
                    })),
                ),
            )
    }

    fn nav_row(
        &self,
        id: &'static str,
        label: &'static str,
        icon: &'static str,
        active: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = crate::i18n::t_resolved(label, cx);
        let tint = if active {
            colors.foreground
        } else {
            colors.muted_foreground
        };
        nav_item(id, active, colors)
            .group(id)
            .a11y_row(label.text, active)
            .a11y_language(label.locale)
            .child(
                svg()
                    .path(icon)
                    .size(px(16.))
                    .flex_shrink_0()
                    .text_color(tint)
                    .group_hover(id, |style| style.text_color(colors.foreground)),
            )
            .child(div().flex_1().min_w_0().truncate().child(label.text))
    }

    /// The folder tree under the Folders label. A folder opens its page; one only notes or
    /// materials reference has no page of its own, so it opens selected on the Folders page.
    fn folder_rows(
        &self,
        route: &Route,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let folders = self.folders.read(cx);
        let library = folders.library();
        let rows = folder_tree(&library.paths, &self.collapsed_folders)
            .into_iter()
            .map(|node| {
                let id = library.ids.get(&node.path).cloned();
                let glyph = folders.icon(&node.path).render(16.);
                (node, id, glyph)
            })
            .collect::<Vec<_>>();
        rows.into_iter()
            .map(|(node, id, glyph)| {
                let FolderNode {
                    path,
                    depth,
                    has_children,
                } = node;
                let active = id
                    .as_ref()
                    .is_some_and(|id| *route == Route::Folder(id.clone()));
                let expanded = !self.collapsed_folders.contains(&path);
                let name = SharedString::from(display_name(&path).to_owned());
                let toggle = path.clone();
                nav_item(
                    SharedString::from(format!("nav-folder-{path}")),
                    active,
                    colors,
                )
                .a11y_row(name.clone(), active)
                .aria_level(depth + 1)
                .when(has_children, |row| row.aria_expanded(expanded))
                .pl(px(8. + FOLDER_INDENT * depth as f32))
                .child(div().flex_shrink_0().child(glyph))
                .child(div().flex_1().min_w_0().truncate().child(name))
                .when(has_children, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("nav-folder-toggle-{path}")))
                            .a11y_button(if expanded { "Collapse" } else { "Expand" })
                            .a11y_language(crate::i18n::SOURCE_LOCALE)
                            .aria_expanded(expanded)
                            .size(px(20.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::FULL)
                            .hover(|style| style.bg(colors.sidebar_accent))
                            .child(
                                svg()
                                    .path("workspace/ArrowRight01Icon.svg")
                                    .size(px(14.))
                                    .text_color(colors.muted_foreground)
                                    .when(expanded, |icon| {
                                        icon.with_transformation(Transformation::rotate(
                                            percentage(0.25),
                                        ))
                                    }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if !this.collapsed_folders.remove(&toggle) {
                                    this.collapsed_folders.insert(toggle.clone());
                                }
                                cx.notify();
                            })),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| match &id {
                    Some(id) => this.navigate(Navigate::Open(Route::Folder(id.clone()), false), cx),
                    None => {
                        this.folders
                            .update(cx, |folders, cx| folders.select(path.clone(), cx));
                        this.navigate(Navigate::Open(Route::Folders, false), cx)
                    }
                }))
            })
            .collect()
    }

    fn sort_menu(
        &self,
        menu: SortMenu,
        view: View,
        opens_right: bool,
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
            .when(!opens_right, |menu| menu.flex_row_reverse())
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
                        .when(opens_right, |submenu| submenu.ml(px(-9.)))
                        .when(!opens_right, |submenu| submenu.mr(px(-9.)))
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
        if self.current_route() != Route::Home || !self.home_shows_timeline(cx) {
            self.sort_menu = None;
        }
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
