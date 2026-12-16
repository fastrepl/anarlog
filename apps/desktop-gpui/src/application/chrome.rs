use std::{cell::Cell, rc::Rc};

use gpui::{
    AnyElement, App, Bounds, Context, Decorations, FocusHandle, Hsla, KeyDownEvent, Keystroke,
    MouseButton, PathBuilder, Pixels, Subscription, Window, WindowButton, WindowButtonLayout,
    anchored, canvas, deferred, div, point, prelude::*, px,
};

use super::ApplicationView;
use crate::{
    ui::{
        a11y::Accessible,
        theme::{radius, system_font, theme},
    },
    workspace::navigation::Route,
};

/// Linux desktops keep app menus out of the window, so its title row carries only the workspace
/// controls and the window buttons; Windows draws the menus as an in-window menu bar.
pub(super) const DRAWS_MENUS: bool = !cfg!(target_os = "linux");

#[derive(Default)]
pub(super) struct Chrome {
    menu: Option<usize>,
    item: usize,
    return_focus: Option<FocusHandle>,
    /// Where the menu titles were drawn; the workspace controls before them vary by route.
    menu_bar: Rc<Cell<Bounds<Pixels>>>,
    /// A bound shortcut runs before the open menu sees its key, so one that ran closes the menu.
    shortcuts: Option<Subscription>,
}

#[derive(Clone, Copy)]
enum Command {
    NewNote,
    Settings,
    Close,
    Quit,
    Edit(&'static str),
    Zoom(crate::zoom::Step),
    Sidebar,
    Fullscreen,
    Link(&'static str),
    About,
}

struct Entry {
    label: &'static str,
    shortcut: &'static str,
    command: Command,
}

const MENUS: [(&str, &[Option<Entry>]); 4] = [
    (
        "File",
        &[
            Some(Entry {
                label: "New Note",
                shortcut: "Ctrl+N",
                command: Command::NewNote,
            }),
            Some(Entry {
                label: "Settings",
                shortcut: "Ctrl+,",
                command: Command::Settings,
            }),
            None,
            Some(Entry {
                label: "Close",
                shortcut: "Alt+F4",
                command: Command::Close,
            }),
            Some(Entry {
                label: "Quit",
                shortcut: "Ctrl+Q",
                command: Command::Quit,
            }),
        ],
    ),
    (
        "Edit",
        &[
            Some(Entry {
                label: "Undo",
                shortcut: "Ctrl+Z",
                command: Command::Edit("ctrl-z"),
            }),
            Some(Entry {
                label: "Redo",
                shortcut: "Ctrl+Y",
                command: Command::Edit("ctrl-y"),
            }),
            None,
            Some(Entry {
                label: "Cut",
                shortcut: "Ctrl+X",
                command: Command::Edit("ctrl-x"),
            }),
            Some(Entry {
                label: "Copy",
                shortcut: "Ctrl+C",
                command: Command::Edit("ctrl-c"),
            }),
            Some(Entry {
                label: "Paste",
                shortcut: "Ctrl+V",
                command: Command::Edit("ctrl-v"),
            }),
            Some(Entry {
                label: "Select All",
                shortcut: "Ctrl+A",
                command: Command::Edit("ctrl-a"),
            }),
        ],
    ),
    (
        "View",
        &[
            Some(Entry {
                label: "Actual Size",
                shortcut: "Ctrl+0",
                command: Command::Zoom(crate::zoom::Step::Reset),
            }),
            Some(Entry {
                label: "Zoom In",
                shortcut: "Ctrl++",
                command: Command::Zoom(crate::zoom::Step::In),
            }),
            Some(Entry {
                label: "Zoom Out",
                shortcut: "Ctrl+-",
                command: Command::Zoom(crate::zoom::Step::Out),
            }),
            None,
            Some(Entry {
                label: "Hide Sidebar",
                shortcut: "Ctrl+\\",
                command: Command::Sidebar,
            }),
            Some(Entry {
                label: "Full Screen",
                shortcut: "F11",
                command: Command::Fullscreen,
            }),
        ],
    ),
    (
        "Help",
        &[
            Some(Entry {
                label: "Documentation",
                shortcut: "",
                command: Command::Link("https://docs.anarlog.so"),
            }),
            None,
            Some(Entry {
                label: "Report a Bug",
                shortcut: "",
                command: Command::Link("https://anarlog.so/discord"),
            }),
            Some(Entry {
                label: "Suggest a Feature",
                shortcut: "",
                command: Command::Link("https://anarlog.so/discord"),
            }),
            None,
            Some(Entry {
                label: "About Anarlog",
                shortcut: "",
                command: Command::About,
            }),
        ],
    ),
];

impl ApplicationView {
    fn open_menu(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) {
        if self.closing || self.writers_paused {
            return;
        }
        if self.chrome.menu.is_none() {
            self.chrome.return_focus = window.focused(cx);
        }
        if self.chrome.shortcuts.is_none() {
            self.chrome.shortcuts = Some(cx.observe_keystrokes(|this, event, _, cx| {
                if event.action.is_some() && this.chrome.menu.take().is_some() {
                    this.chrome.return_focus = None;
                    cx.notify();
                }
            }));
        }
        self.chrome.menu = Some(index);
        self.chrome.item = 0;
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.menu = None;
        if let Some(focus) = self.chrome.return_focus.take() {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn menu_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        if self.closing || self.writers_paused {
            return;
        }
        match command {
            Command::NewNote => {
                if self.product.is_some() {
                    self.leave_product(Route::Home, cx);
                }
                if self.product.is_none() {
                    self.workspace.update(cx, |view, cx| view.create(false, cx));
                }
            }
            Command::Settings => self.leave_product(Route::settings("app"), cx),
            Command::Close => self.close_main(window, cx),
            Command::Quit => self.quit_now(window, cx),
            Command::Edit(key) => window.defer(cx, move |window, cx| {
                window.dispatch_keystroke(Keystroke::parse(key).expect("menu shortcut"), cx);
            }),
            Command::Zoom(step) => crate::zoom::apply(step, cx),
            Command::Sidebar => self
                .workspace
                .update(cx, |view, cx| view.toggle_sidebar(cx)),
            Command::Fullscreen => window.toggle_fullscreen(),
            Command::Link(url) => cx.open_url(url),
            Command::About => self.show_about(cx),
        }
    }

    pub(super) fn chrome_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.has_window_chrome() {
            return false;
        }
        let key = &event.keystroke;
        if key.key == "f11" {
            window.toggle_fullscreen();
            return true;
        }
        if key.modifiers.alt && key.key == "f4" {
            self.close_main(window, cx);
            return true;
        }
        if DRAWS_MENUS
            && key.modifiers.alt
            && let Some(index) = ["f", "e", "v", "h"]
                .iter()
                .position(|letter| *letter == key.key)
        {
            self.open_menu(index, window, cx);
            return true;
        }
        let Some(menu) = self.chrome.menu else {
            return false;
        };
        if key.modifiers.control || key.modifiers.platform {
            self.close_menu(window, cx);
            return false;
        }
        let entries = MENUS[menu].1;
        match key.key.as_str() {
            "escape" | "tab" => self.close_menu(window, cx),
            "left" => self.open_menu((menu + MENUS.len() - 1) % MENUS.len(), window, cx),
            "right" => self.open_menu((menu + 1) % MENUS.len(), window, cx),
            "up" | "down" => {
                let step = if key.key == "down" {
                    1
                } else {
                    entries.len() - 1
                };
                loop {
                    self.chrome.item = (self.chrome.item + step) % entries.len();
                    if entries[self.chrome.item].is_some() {
                        break;
                    }
                }
                cx.notify();
            }
            "enter" | "space" => {
                if let Some(entry) = &entries[self.chrome.item] {
                    self.menu_command(entry.command, window, cx);
                }
            }
            _ => {}
        }
        true
    }

    /// The workspace's control at the title bar's start: the sidebar toggle, or the way back to
    /// Home. None while another page replaces the workspace or input is blocked.
    fn toolbar(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.product.is_some() || self.closing || self.writers_paused {
            return None;
        }
        Some(self.workspace.update(cx, |workspace, cx| {
            workspace.toolbar_leading(window, cx).into_any_element()
        }))
    }

    /// None when the row would stay empty: on Linux under a desktop-drawn title bar while a page
    /// without the workspace's top row is open.
    pub(super) fn title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let buttons = window_buttons(window, cx);
        let draws_title_bar = buttons.is_some();
        if !DRAWS_MENUS
            && !draws_title_bar
            && (self.product.is_some() || !self.workspace.read(cx).has_toolbar())
        {
            return None;
        }
        let colors = theme(window);
        let leading = self.toolbar(window, cx);
        let menu_bar = self.chrome.menu_bar.clone();
        let [start, end] = buttons.unwrap_or_default();
        let bar = div()
            .h(px(40.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(colors.border)
            .font_family(system_font(cx))
            .text_sm()
            .line_height(px(20.))
            .text_color(colors.muted_foreground)
            .when(!start.is_empty(), |bar| {
                bar.child(self.window_button_group(start, window, cx))
            })
            .when_some(leading, |bar, leading| {
                bar.child(div().ml_2().child(leading))
            })
            .when(DRAWS_MENUS, |bar| {
                bar.child(
                    div()
                        .relative()
                        .ml_2()
                        .flex()
                        .child(
                            canvas(move |bounds, _, _| menu_bar.set(bounds), |_, (), _, _| {})
                                .absolute()
                                .size_full(),
                        )
                        .children(MENUS.iter().enumerate().map(|(index, (label, _))| {
                            let label = crate::i18n::t_resolved(label, cx);
                            div()
                                .id(("application-menu", index))
                                .a11y_button(label.text)
                                .a11y_language(label.locale)
                                .w(px(46.))
                                .h(px(28.))
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .when(self.chrome.menu == Some(index), |view| {
                                    view.bg(colors.accent).text_color(colors.foreground)
                                })
                                .hover(|style| {
                                    style.bg(colors.accent).text_color(colors.foreground)
                                })
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default()
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.chrome.menu == Some(index) {
                                        this.close_menu(window, cx);
                                    } else {
                                        this.open_menu(index, window, cx);
                                    }
                                }))
                                .on_hover(cx.listener(move |this, hovered, window, cx| {
                                    if *hovered
                                        && this.chrome.menu.is_some()
                                        && this.chrome.menu != Some(index)
                                    {
                                        this.open_menu(index, window, cx);
                                    }
                                }))
                                .child(label.text)
                        })),
                )
            })
            .child(if draws_title_bar {
                div()
                    .flex_1()
                    .h_full()
                    .min_w(px(16.))
                    .id("window-drag")
                    .debug_selector(|| "window-drag".into())
                    .on_mouse_down(MouseButton::Left, |event, window, _| {
                        if event.click_count == 2 {
                            crate::platform::windows::toggle_maximize(window);
                        } else {
                            #[cfg(not(test))]
                            crate::platform::windows::start_window_move(window);
                            #[cfg(test)]
                            let _ = window;
                        }
                    })
                    .when(
                        cfg!(target_os = "linux") && window.window_controls().window_menu,
                        |area| {
                            area.on_mouse_down(MouseButton::Right, |event, window, _| {
                                window.show_window_menu(event.position)
                            })
                        },
                    )
                    .into_any_element()
            } else {
                div().flex_1().min_w(px(16.)).into_any_element()
            })
            .map(|bar| {
                if end.is_empty() {
                    bar.pr_1()
                } else {
                    bar.child(self.window_button_group(end, window, cx))
                }
            });
        Some(bar)
    }

    fn window_button_group(
        &self,
        buttons: Vec<WindowButton>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = theme(window);
        let maximized = window.is_maximized();
        let linux = cfg!(target_os = "linux");
        div()
            .h_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .when(linux, |group| group.px_2().gap(px(6.)))
            .children(buttons.into_iter().map(|button| {
                let id = match button {
                    WindowButton::Minimize => "Minimize",
                    WindowButton::Maximize => "Maximize",
                    WindowButton::Close => "Close",
                };
                let restores = linux && maximized && button == WindowButton::Maximize;
                let label = crate::i18n::t_resolved(if restores { "Restore" } else { id }, cx);
                let control = div()
                    .id(id)
                    .a11y_button(label.text)
                    .a11y_language(label.locale)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(colors.foreground)
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(cx.listener(move |this, _, window, cx| match button {
                        WindowButton::Minimize => window.minimize_window(),
                        WindowButton::Maximize => crate::platform::windows::toggle_maximize(window),
                        WindowButton::Close => this.close_main(window, cx),
                    }));
                if linux {
                    control
                        .size(px(24.))
                        .rounded(radius::FULL)
                        .hover(|style| style.bg(colors.accent))
                        .child(symbolic_glyph(button, maximized, colors.muted_foreground))
                } else {
                    control
                        .w(px(46.))
                        .h_full()
                        .hover(move |style| {
                            if button == WindowButton::Close {
                                style
                                    .bg(gpui::rgb(0xc42b1c))
                                    .text_color(gpui::rgb(0xffffff))
                            } else {
                                style.bg(colors.accent)
                            }
                        })
                        .child(match button {
                            WindowButton::Minimize => div()
                                .w(px(10.))
                                .h(px(1.))
                                .bg(colors.foreground)
                                .into_any_element(),
                            WindowButton::Maximize => div()
                                .size(px(10.))
                                .border_1()
                                .border_color(colors.foreground)
                                .when(maximized, |view| view.shadow_sm())
                                .into_any_element(),
                            WindowButton::Close => div().text_lg().child("×").into_any_element(),
                        })
                }
            }))
    }

    pub(super) fn title_menu(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let menu = self.chrome.menu?;
        let colors = theme(window);
        let menu_title = crate::i18n::t_resolved(MENUS[menu].0, cx);
        Some(
            deferred(
                anchored()
                    .position(point(
                        self.chrome.menu_bar.get().origin.x + px(menu as f32 * 46.),
                        px(40.),
                    ))
                    .snap_to_window()
                    .child(
                        div()
                            .id("application-menu-popup")
                            .debug_selector(move || {
                                format!("application-menu-{}", MENUS[menu].0.to_ascii_lowercase())
                            })
                            .a11y_group(gpui::Role::Menu, menu_title.text)
                            .a11y_language(menu_title.locale)
                            .w(px(224.))
                            .p_1()
                            .rounded(radius::LG)
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.card)
                            .shadow_lg()
                            .font_family(system_font(cx))
                            .text_sm()
                            .line_height(px(20.))
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_mouse_down_out(cx.listener(
                                |this, event: &gpui::MouseDownEvent, window, cx| {
                                    let in_menu_bar =
                                        this.chrome.menu_bar.get().contains(&event.position);
                                    if !in_menu_bar {
                                        this.close_menu(window, cx);
                                    }
                                },
                            ))
                            .children(MENUS[menu].1.iter().enumerate().map(|(index, entry)| {
                                let Some(entry) = entry else {
                                    return div()
                                        .h(px(1.))
                                        .my_1()
                                        .bg(colors.border)
                                        .into_any_element();
                                };
                                let command = entry.command;
                                let label = crate::i18n::t_resolved(
                                    if matches!(command, Command::Sidebar)
                                        && !self.workspace.read(cx).sidebar_expanded()
                                    {
                                        "Show Sidebar"
                                    } else {
                                        entry.label
                                    },
                                    cx,
                                );
                                div()
                                    .id(("application-menu-entry", index))
                                    .a11y_menu_item(label.text)
                                    .a11y_language(label.locale)
                                    .px_3()
                                    .py(px(6.))
                                    .rounded(radius::FULL)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .cursor_pointer()
                                    .when(index == self.chrome.item, |view| view.bg(colors.accent))
                                    .on_hover(cx.listener(move |this, hovered, _, cx| {
                                        if *hovered {
                                            this.chrome.item = index;
                                            cx.notify();
                                        }
                                    }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.menu_command(command, window, cx)
                                    }))
                                    .child(label.text)
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_foreground)
                                            .child(entry.shortcut),
                                    )
                                    .into_any_element()
                            })),
                    ),
            )
            .into_any_element(),
        )
    }
}

/// The window buttons the title row draws before and after its menus, or None when the desktop
/// draws the title bar. Linux follows the desktop's button layout and supported controls.
fn window_buttons(window: &Window, cx: &App) -> Option<[Vec<WindowButton>; 2]> {
    let min_max_close = [
        WindowButton::Minimize,
        WindowButton::Maximize,
        WindowButton::Close,
    ];
    if !cfg!(target_os = "linux") {
        return Some([Vec::new(), min_max_close.to_vec()]);
    }
    let (decorations, layout) = (window.window_decorations(), cx.button_layout());
    #[cfg(debug_assertions)]
    let (decorations, layout) = cx
        .try_global::<super::DesktopDecorations>()
        .map_or((decorations, layout), |desktop| {
            (desktop.0, Some(desktop.1))
        });
    if matches!(decorations, Decorations::Server) {
        return None;
    }
    let layout = layout.unwrap_or(WindowButtonLayout {
        left: [None; 3],
        right: min_max_close.map(Some),
    });
    let controls = window.window_controls();
    Some([layout.left, layout.right].map(|side| {
        side.into_iter()
            .flatten()
            .filter(|button| match button {
                WindowButton::Minimize => controls.minimize,
                WindowButton::Maximize => controls.maximize,
                WindowButton::Close => true,
            })
            .collect()
    }))
}

/// GNOME's symbolic window-control glyphs on its 16px icon grid.
fn symbolic_glyph(button: WindowButton, maximized: bool, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let strokes: &[(&[(f32, f32)], bool)] = match button {
                WindowButton::Minimize => &[(&[(4.5, 11.5), (11.5, 11.5)], false)],
                WindowButton::Maximize if maximized => &[
                    (&[(4.5, 6.5), (9.5, 6.5), (9.5, 11.5), (4.5, 11.5)], true),
                    (
                        &[(6.5, 6.5), (6.5, 4.5), (11.5, 4.5), (11.5, 9.5), (9.5, 9.5)],
                        false,
                    ),
                ],
                WindowButton::Maximize => {
                    &[(&[(4.5, 4.5), (11.5, 4.5), (11.5, 11.5), (4.5, 11.5)], true)]
                }
                WindowButton::Close => &[
                    (&[(4.5, 4.5), (11.5, 11.5)], false),
                    (&[(11.5, 4.5), (4.5, 11.5)], false),
                ],
            };
            let at = |(x, y): (f32, f32)| bounds.origin + point(px(x), px(y));
            let mut path = PathBuilder::stroke(px(1.5));
            for (points, closed) in strokes {
                path.move_to(at(points[0]));
                for &next in &points[1..] {
                    path.line_to(at(next));
                }
                if *closed {
                    path.close();
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(16.))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use desktop_runtime::{Profile, RuntimeState, ServiceError};
    use gpui::Focusable;

    use super::*;

    /// Shortcuts became bound actions, which run before the open menu sees their keys. Without
    /// closing it, the menu stayed open over the shortcut's result and swallowed the next keys.
    #[gpui::test]
    fn a_shortcut_pressed_with_a_menu_open_runs_and_closes_the_menu(cx: &mut gpui::TestAppContext) {
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.bind_keys(crate::native_events::workspace_bindings(cx));
        });
        let root = profile.path().to_path_buf();
        let rt = runtime.clone();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                rt,
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root.clone(),
                    database_dir: root.clone(),
                    pointer: Some(root.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let app = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cx.read(|cx| app.read(cx).native_ready()) {
            assert!(Instant::now() < deadline, "native services never started");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        let draw = |cx: &mut gpui::TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        };
        window
            .update(cx, |app, window, cx| {
                app.workspace.focus_handle(cx).focus(window, cx)
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |app, window, cx| app.open_menu(0, window, cx))
            .unwrap();
        draw(cx);
        cx.simulate_keystrokes(window.into(), "secondary-\\");
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(
                !app.workspace.read(cx).sidebar_expanded(),
                "the shortcut ran"
            );
            assert_eq!(app.chrome.menu, None, "and closed the menu");
        });
        let _ = futures::executor::block_on(runtime.shutdown());
    }
}
