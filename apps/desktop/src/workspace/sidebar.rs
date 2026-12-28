use std::sync::Arc;

use desktop_runtime::ServiceError;
use gpui::{
    AnyView, App, Context, Entity, Focusable, KeyDownEvent, MouseButton, Pixels, Render,
    ScrollHandle, Subscription, Task, WeakEntity, Window, div, prelude::*, px, svg,
};

use super::{
    folders,
    navigation::Route,
    resource_list::Glyph,
    shell::{Navigate, WorkspaceAction, WorkspaceView},
};
use crate::product::trial;
use crate::ui::a11y::Accessible;
use crate::ui::input::{InputEvent, TextInput};
use crate::ui::theme::{Theme, radius, theme};

pub(super) const CHROME_BUTTON_SIZE: f32 = 28.;

#[derive(Default)]
pub(super) struct SidebarFolders {
    scroll: ScrollHandle,
    draft: Option<FolderDraft>,
    reveal: Option<Arc<str>>,
}

struct FolderDraft {
    name: Entity<TextInput>,
    suggested_base: Option<&'static str>,
    _subscriptions: [Subscription; 2],
}

impl SidebarFolders {
    pub(super) fn editing(&self) -> bool {
        self.draft.is_some()
    }
}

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

pub(crate) fn nav_item(
    id: impl Into<gpui::ElementId>,
    active: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(28.))
        .flex_shrink_0()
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

impl WorkspaceView {
    pub fn sidebar_expanded(&self) -> bool {
        match self.current_route() {
            Route::Home => self.home_sidebar,
            route => route.custom_sidebar() || self.page_sidebar,
        }
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        match self.current_route() {
            Route::Home => self.home_sidebar = !self.home_sidebar,
            route if route.custom_sidebar() => return,
            _ => self.page_sidebar = !self.page_sidebar,
        }
        self.folders
            .update(cx, |folders, cx| folders.close_folder_menu(cx));
        cx.emit(WorkspaceAction::SidebarChanged);
        cx.notify();
    }

    pub(super) fn editing_folder(&self, cx: &App) -> bool {
        self.sidebar_folders.editing()
            || (self.folders.read(cx).creating()
                && matches!(self.current_route(), Route::Folders | Route::Folder(_)))
    }

    fn start_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_folders.scroll.set_offset(Default::default());
        if let Some(draft) = &self.sidebar_folders.draft {
            draft.name.focus_handle(cx).focus(window, cx);
            cx.notify();
            return;
        }
        self.sidebar_folders.reveal = None;
        let label = crate::i18n::t("Folder name", cx);
        let base = crate::i18n::t("New folder", cx);
        let paths = self
            .folders
            .read(cx)
            .library()
            .paths
            .iter()
            .map(|path| path.to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        let mut initial = base.to_owned();
        let mut suffix = 2;
        while paths.contains(&initial.to_lowercase()) {
            initial = format!("{base} {suffix}");
            suffix += 1;
        }
        let name = cx.new(|cx| {
            let mut name = TextInput::new("", cx)
                .inline()
                .label(label)
                .text_size(px(13.));
            name.set_text(initial, cx);
            name.select_all(cx);
            name
        });
        let focus = name.focus_handle(cx);
        let submit = cx.subscribe_in(&name, window, |this, _, event, window, cx| match event {
            InputEvent::Submitted => this.commit_folder(true, window, cx),
            InputEvent::Changed => {
                if let Some(draft) = &mut this.sidebar_folders.draft {
                    draft.suggested_base = None;
                }
            }
            InputEvent::Rejected => {}
        });
        let blurred = name.clone();
        let blur = cx.on_blur(&focus, window, move |this, window, cx| {
            let id = blurred.entity_id();
            let save = move |this: &mut Self, cx: &mut Context<Self>| {
                let draft = this.sidebar_folders.draft.as_ref();
                if draft.is_some_and(|draft| draft.name.entity_id() == id) {
                    this.save_folder(false, cx)
                } else {
                    Task::ready(Ok(()))
                }
            };
            if !trial::hold_save(&blurred, window, cx, save) {
                this.commit_folder(false, window, cx);
            }
        });
        self.sidebar_folders.draft = Some(FolderDraft {
            name,
            suggested_base: Some(base),
            _subscriptions: [submit, blur],
        });
        focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn commit_folder(
        &mut self,
        submitted: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focused = self
            .sidebar_folders
            .draft
            .as_ref()
            .is_some_and(|draft| draft.name.focus_handle(cx).is_focused(window));
        self.save_folder(submitted, cx).detach();
        if focused && !self.sidebar_folders.editing() {
            self.focus.focus(window, cx);
        }
    }

    fn save_folder(
        &mut self,
        submitted: bool,
        cx: &mut Context<Self>,
    ) -> Task<desktop_runtime::Result<()>> {
        let Some(draft) = self.sidebar_folders.draft.as_ref() else {
            return Task::ready(Ok(()));
        };
        let name: Arc<str> = draft.name.read(cx).buffer.text.trim().into();
        let suggested_base = draft.suggested_base;
        let folded = name.to_lowercase();
        let error = if !folders::valid_root_name(&name) {
            Some("Enter a valid folder name.")
        } else if suggested_base.is_none()
            && self
                .folders
                .read(cx)
                .library()
                .paths
                .iter()
                .any(|path| path.to_lowercase() == folded)
        {
            Some("A folder with this name already exists.")
        } else {
            None
        };
        if submitted && let Some(error) = error {
            draft.name.update(cx, |input, cx| input.select_all(cx));
            self.set_status(crate::i18n::t_resolved(error, cx), cx);
            return Task::ready(Ok(()));
        }
        self.sidebar_folders.draft = None;
        cx.notify();
        if let Some(error) = error {
            if name.is_empty() {
                return Task::ready(Ok(()));
            }
            self.set_status(crate::i18n::t_resolved(error, cx), cx);
            return Task::ready(Err(ServiceError::Failed(error.into())));
        }
        let reply = folders::create_root(&self.runtime, name, suggested_base);
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            if !matches!(result, Err(ServiceError::Conflict)) {
                crate::log_err!(result.as_ref());
            }
            let error = match result {
                Ok(path) => {
                    let _ = this.update(cx, |this, cx| {
                        if !this.sidebar_folders.editing() {
                            this.sidebar_folders.reveal = Some(path);
                            cx.notify();
                        }
                    });
                    return Ok(());
                }
                Err(ServiceError::Conflict) => "A folder with this name already exists.",
                Err(_) => "Could not save the folder.",
            };
            let _ = this.update(cx, |this, cx| {
                this.set_status(crate::i18n::t_resolved(error, cx), cx)
            });
            Err(ServiceError::Failed(error.into()))
        })
    }

    fn folder_input(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let draft = self.sidebar_folders.draft.as_ref()?;
        Some(
            nav_item("sidebar-folder-draft", true, colors)
                .px(px(7.))
                .border_1()
                .border_color(colors.ring)
                .bg(colors.card)
                .cursor_text()
                .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.sidebar_folders.draft = None;
                        this.focus.focus(window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex_shrink_0()
                        .child(Glyph::folder_default().render(16.)),
                )
                .child(div().min_w_0().flex_1().child(draft.name.clone())),
        )
    }

    pub(crate) fn toolbar_leading(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let colors = theme(window);
        let expanded = self.sidebar_expanded();
        let route = self.current_route();
        let back_home = route.note().then(|| {
            back_home(colors, cx).on_click(
                cx.listener(|this, _, _, cx| this.navigate(Navigate::Open(Route::Home, false), cx)),
            )
        });
        let toggle = (!route.custom_sidebar() && (expanded || !route.note()))
            .then(|| self.sidebar_toggle(window, cx));
        let upcoming = !expanded && self.library.read(cx).has_upcoming_meeting();
        div()
            .flex()
            .items_center()
            .gap_1()
            .children(toggle.map(|control| {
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
            .children(back_home)
    }

    fn sidebar_toggle(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let (id, label) = if self.sidebar_expanded() {
            ("hide-sidebar", "Hide sidebar")
        } else {
            ("show-sidebar", "Show sidebar")
        };
        let label = crate::i18n::t_resolved(label, cx);
        chrome_button(id, "workspace/SidebarLeftIcon.svg", theme(window))
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
    }

    pub(crate) fn has_toolbar(&self) -> bool {
        let route = self.current_route();
        matches!(route, Route::Settings(_)) || !route.custom_sidebar()
    }

    fn new_folder_button(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let label = crate::i18n::t_resolved("New folder", cx);
        chrome_button(
            "sidebar-new-folder",
            "workspace/FolderAddIcon.svg",
            theme(window),
        )
        .flex_shrink_0()
        .a11y_button(label.text)
        .a11y_language(label.locale)
        .tooltip(crate::ui::components::tooltip(label.text))
        .when(!self.sidebar_folders.editing(), |button| {
            button
                .track_focus(&self.new_folder_focus)
                .when(self.new_folder_focus.is_focused(window), |button| {
                    button.border_1().border_color(theme(window).ring)
                })
        })
        .on_click(cx.listener(|this, _, window, cx| {
            cx.stop_propagation();
            this.start_folder(window, cx);
        }))
    }

    pub(super) fn top_row(
        &self,
        with_control: bool,
        left: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.has_toolbar() || (!with_control && !cfg!(target_os = "macos")) {
            return None;
        }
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
                .when(with_control && !self.sidebar_sliding(), |row| {
                    row.child(self.toolbar_leading(window, cx))
                })
                .child(crate::platform::windows::title_area()),
        )
    }

    pub(super) fn library_nav(
        &mut self,
        route: &Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let folders = !route.custom_sidebar();
        let header = self.top_row(true, px(4.), window, cx).map(|row| {
            row.when(folders, |row| {
                row.pr_1().child(self.new_folder_button(window, cx))
            })
        });
        div()
            .flex()
            .flex_col()
            .when(folders, |nav| nav.track_focus(&self.sidebar_focus))
            .when(self.sidebar_folders.editing(), |nav| {
                nav.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        let draft = this.sidebar_folders.draft.as_ref();
                        if !draft.is_some_and(|draft| trial::covers(&draft.name, window, cx)) {
                            this.commit_folder(false, window, cx);
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| this.commit_folder(false, window, cx)),
                    )
            })
            .children(header)
            .child(crate::application::toasts::keep_clear())
            .child(self.navigation(route, window, cx))
    }

    pub(super) fn navigation(
        &mut self,
        route: &Route,
        window: &mut Window,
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
                    .track_scroll(&self.sidebar_folders.scroll)
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .a11y_group(gpui::Role::List, folders.text)
                    .a11y_language(folders.locale)
                    .gap(px(2.))
                    .children(self.folder_input(colors, cx))
                    .children(self.folder_rows(route, window, cx)),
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

    fn folder_rows(
        &mut self,
        route: &Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let reveal = self.sidebar_folders.reveal.clone();
        let scroll = &self.sidebar_folders.scroll;
        let (rows, revealed) = self.folders.update(cx, |folders, cx| {
            folders.render_outline("", Some(route), reveal.as_ref(), scroll, window, cx)
        });
        if let Some(index) = revealed {
            self.sidebar_folders.scroll.scroll_to_item(index);
            self.sidebar_folders.reveal = None;
        }
        rows
    }
}

pub(super) fn back_home(colors: crate::ui::theme::Theme, cx: &App) -> gpui::Stateful<gpui::Div> {
    let home = crate::i18n::t_resolved("Home", cx);
    let icon = |path| {
        svg()
            .path(path)
            .flex_shrink_0()
            .text_color(colors.muted_foreground)
            .group_hover("back-home", |style| style.text_color(colors.foreground))
    };
    crate::ui::components::raised(div(), colors)
        .id("back-home")
        .group("back-home")
        .h(px(28.))
        .px_2()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.border)
        .flex()
        .items_center()
        .gap(px(2.))
        .cursor_pointer()
        .hover(move |style| style.bg(crate::ui::components::raised_fill(colors, true)))
        .a11y_button(home.text)
        .a11y_language(home.locale)
        .child(icon("workspace/ArrowLeft01Icon.svg").size(px(14.)))
        .child(icon("workspace/Home03Icon.svg").size(px(16.)))
}

pub(super) fn title_bar_height(cx: &App) -> Pixels {
    crate::zoom::title_bar_height(cx)
}

pub(super) struct TitleBarLeading(pub(super) WeakEntity<WorkspaceView>);

impl Render for TitleBarLeading {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let gutter = crate::zoom::window_controls_gutter(cx);
        let control = self
            .0
            .update(cx, |workspace, cx| {
                (!workspace.sidebar_expanded()).then(|| workspace.toolbar_leading(window, cx))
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

pub(super) fn title_bar(leading: &AnyView, header: impl IntoElement, cx: &App) -> gpui::Div {
    div()
        .h(title_bar_height(cx))
        .flex_shrink_0()
        .flex()
        .items_center()
        .child(leading.clone())
        .child(header)
}
