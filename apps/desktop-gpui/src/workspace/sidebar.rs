//! Sidebar chrome ported from `main/sidebar-timeline-chrome.tsx`: the top row's controls (the
//! sidebar toggle or the way back to Home at the start, search and new note at the end) and the
//! navigation sidebar.

use gpui::{Context, SharedString, Transformation, Window, div, percentage, prelude::*, px, svg};

use super::{
    folders::{FolderNode, display_name, folder_tree},
    navigation::Route,
    shell::{Navigate, WorkspaceView},
};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{Theme, radius, theme};

/// Each level of subfolders indents by an icon's width.
const FOLDER_INDENT: f32 = 16.;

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
    /// The top row's leading control: the sidebar toggle, or on a note page with the sidebar
    /// hidden the way back to Home. It carries the shipping red dot while the sidebar is hidden
    /// and a meeting is about to start.
    pub(crate) fn toolbar_leading(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let expanded = self.sidebar.expanded;
        let route = self.current_route();
        // A custom sidebar can't be hidden, so its routes get no toggle.
        let control = if route.custom_sidebar() {
            None
        } else if !expanded && route.note() {
            let home = crate::i18n::t_resolved("Home", cx);
            let icon = |path| {
                svg()
                    .path(path)
                    .flex_shrink_0()
                    .text_color(colors.muted_foreground)
                    .group_hover("back-home", |style| style.text_color(colors.foreground))
            };
            Some(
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
                    .child(icon("workspace/Home03Icon.svg").size(px(16.))),
            )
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
        div().flex().items_center().children(control.map(|control| {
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

    /// The top row's trailing controls: search, then a new note at the end.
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

    /// Whether the route keeps the top row, as every route with the navigation sidebar does.
    /// That includes Settings while native services start or after they failed to; custom
    /// sidebars carry their own header beside the window controls instead.
    pub(crate) fn has_toolbar(&self) -> bool {
        let route = self.current_route();
        matches!(route, Route::Settings(_)) || !route.custom_sidebar()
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
                        div().mt_3().h(px(24.)).flex().items_center().child(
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
                        ),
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
}
