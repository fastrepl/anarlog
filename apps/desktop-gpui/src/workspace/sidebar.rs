//! Sidebar chrome ported from `main/sidebar-timeline-chrome.tsx`: the top row's control (the
//! sidebar toggle, or the way back to Home) and the navigation sidebar.

use gpui::{
    AnyView, App, Context, Pixels, Render, SharedString, Transformation, WeakEntity, Window, div,
    percentage, prelude::*, px, svg,
};

use super::{
    folders::{FolderNode, display_name, folder_tree},
    navigation::Route,
    shell::{Navigate, WorkspaceView},
};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{Theme, radius, theme};

/// Each level of subfolders indents by an icon's width.
const FOLDER_INDENT: f32 = 16.;
pub(super) const CHROME_BUTTON_SIZE: f32 = 28.;

fn chrome_button(id: &'static str, icon: &'static str, colors: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .group(id)
        .relative()
        .size(px(CHROME_BUTTON_SIZE))
        .rounded(radius::FULL)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent))
        .child(
            svg()
                .path(icon)
                .size(px(16.))
                .text_color(colors.muted_foreground)
                .group_hover(id, |style| style.text_color(colors.foreground)),
        )
}

/// A navigation row: the active fill, or a hover fill, behind its icon and label.
pub(crate) fn nav_item(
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
            // One glyph for both states, so the toggle doesn't change as the sidebar opens.
            let (id, label) = if expanded {
                ("hide-sidebar", "Hide sidebar")
            } else {
                ("show-sidebar", "Show sidebar")
            };
            let label = crate::i18n::t_resolved(label, cx);
            Some(
                chrome_button(id, "workspace/SidebarLeftIcon.svg", colors)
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

    /// Whether the route keeps the top row, as every route with the navigation sidebar does.
    /// That includes Settings while native services start or after they failed to; custom
    /// sidebars carry their own header beside the window controls instead.
    pub(crate) fn has_toolbar(&self) -> bool {
        let route = self.current_route();
        matches!(route, Route::Settings(_)) || !route.custom_sidebar()
    }

    /// macOS draws no title bar, so the top row sits beside the traffic lights at the top of the
    /// sidebar, and the surface keeps an empty row of the same height where the window drags,
    /// which takes the control while the sidebar is hidden. Views with a header draw it there
    /// instead (`title_bar`). None on other platforms and routes. `left` is how far the row
    /// starts from the window's edge, so the control lands at the same place either way.
    pub(super) fn top_row(
        &self,
        with_control: bool,
        left: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !cfg!(target_os = "macos") || !self.has_toolbar() {
            return None;
        }
        // Without the control the row starts beside the open sidebar, clear of the traffic
        // lights, so all of it is title-bar space.
        let gutter = if with_control {
            crate::zoom::window_controls_gutter(cx)
        } else {
            px(0.)
        };
        Some(
            div()
                .h(title_bar_height(cx))
                .flex_shrink_0()
                .pl(gutter - left)
                .flex()
                .items_center()
                .when(with_control, |row| {
                    row.child(self.toolbar_leading(window, cx))
                })
                .child(crate::platform::windows::title_area()),
        )
    }

    /// The navigation that replaces the timeline in the sidebar: the folders, which scroll, then
    /// Settings pinned to the bottom. Home, Calendar, Templates, Contacts and the Folders page open
    /// from Home, the top row and Settings instead.
    pub(super) fn navigation(
        &self,
        route: &Route,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = theme(window);
        let label = crate::i18n::t_resolved("Workspace", cx);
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
                    .a11y_group(gpui::Role::List, folders.text)
                    .a11y_language(folders.locale)
                    .gap(px(2.))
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

    /// The folder tree, which needs no visible heading. A folder opens its page, and clicking the
    /// open folder again goes back to Home; one only notes or materials reference has no page of
    /// its own, so it opens selected on the Folders page.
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
                    Some(_) if active => this.navigate(Navigate::Open(Route::Home, false), cx),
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

/// The macOS top row's height, which centres its 28px controls on the traffic lights.
pub(super) fn title_bar_height(cx: &App) -> Pixels {
    crate::zoom::title_bar_height(cx)
}

/// The start of a main-pane header that takes the surface's top row's place on macOS: that row's
/// gutter and control while the sidebar is hidden, then title-bar space up to the header. The
/// header starts closer after the control than beside the sidebar, so it reads as one group.
pub(super) struct TitleBarLeading(pub(super) WeakEntity<WorkspaceView>);

impl Render for TitleBarLeading {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let gutter = crate::zoom::window_controls_gutter(cx);
        let control = self
            .0
            .update(cx, |workspace, cx| {
                (!workspace.sidebar.expanded).then(|| workspace.toolbar_leading(window, cx))
            })
            .ok()
            .flatten();
        let inset = if control.is_some() { px(8.) } else { px(12.) };
        div()
            .flex_shrink_0()
            .h_full()
            .flex()
            .items_center()
            .when_some(control, |leading, control| {
                leading.pl(gutter).child(control)
            })
            .child(crate::platform::windows::title_area().flex_none().w(inset))
    }
}

/// A main-pane header as the macOS title bar: the workspace's `TitleBarLeading`, then `header`,
/// at the top row's height. The leading insets the header, and the header's empty space should be
/// `title_area`.
pub(super) fn title_bar(leading: &AnyView, header: impl IntoElement, cx: &App) -> gpui::Div {
    div()
        .h(title_bar_height(cx))
        .flex_shrink_0()
        .flex()
        .items_center()
        .child(leading.clone())
        .child(header)
}
