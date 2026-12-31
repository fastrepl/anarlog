use std::{cell::Cell, rc::Rc, sync::Arc};

use desktop_runtime::{CancellationToken, RuntimeHandle};
use futures::{
    FutureExt,
    future::{Either, select},
};
use gpui::{
    AnyElement, App, Context, FocusHandle, Global, Hsla, IntoElement, KeyDownEvent, Pixels, Point,
    SharedString, Stateful, Subscription, Window, div, prelude::*, px, rgb, svg,
};
use serde_json::Value;

use super::catalog_icons::{self, TEMPLATE_ICONS};
use crate::ui::a11y::Accessible;
use crate::ui::{
    components::{BUTTON_HEIGHT, Button, ButtonVariant, floating},
    input::TextInput,
    theme::{Theme, inset, radius},
};

pub fn watch<T: 'static>(
    runtime: &RuntimeHandle,
    sql: &'static str,
    cancel: CancellationToken,
    cx: &mut Context<T>,
    apply: impl Fn(&mut T, Result<Vec<Value>, String>, &mut Context<T>) + 'static,
) {
    spawn_watch(runtime.watch_query(sql.into(), vec![]), cancel, cx, apply);
}

pub fn follow<T: 'static>(
    runtime: &RuntimeHandle,
    sql: &'static str,
    cancel: CancellationToken,
    cx: &mut Context<T>,
    apply: impl Fn(&mut T, Result<Vec<Value>, String>, &mut Context<T>) + 'static,
) {
    spawn_watch(runtime.follow_query(sql.into(), vec![]), cancel, cx, apply);
}

pub fn watch_changes<T: 'static>(
    runtime: &RuntimeHandle,
    sql: &'static str,
    cancel: CancellationToken,
    cx: &mut Context<T>,
    apply: impl Fn(&mut T, Result<Vec<Value>, String>, &mut Context<T>) + 'static,
) {
    spawn_watch(runtime.watch_changes(sql.into(), vec![]), cancel, cx, apply);
}

fn spawn_watch<T: 'static>(
    reply: desktop_runtime::Result<desktop_runtime::Reply<desktop_runtime::QueryWatch>>,
    cancel: CancellationToken,
    cx: &mut Context<T>,
    apply: impl Fn(&mut T, Result<Vec<Value>, String>, &mut Context<T>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let mut watch = match async { reply?.receive().await }.await {
            Ok(watch) => watch,
            Err(error) => {
                let _ = this.update(cx, |this, cx| apply(this, Err(error.to_string()), cx));
                return;
            }
        };
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let rows = watch.snapshots.borrow_and_update().rows.clone();
            let result = match watch
                .terminal_error()
                .or_else(|| watch.errors.try_recv().ok())
            {
                Some(error) => Err(error.to_string()),
                None => Ok(rows.to_vec()),
            };
            if this.update(cx, |this, cx| apply(this, result, cx)).is_err()
                || watch.terminal_error().is_some()
            {
                break;
            }
            match select(
                watch.snapshots.changed().boxed(),
                cancel.cancelled().boxed(),
            )
            .await
            {
                Either::Left((Ok(()), _)) => {}
                _ => break,
            }
        }
        let _ = watch.unsubscribe().await;
    })
    .detach();
}

#[derive(Clone, Debug, Hash, PartialEq)]
pub enum Glyph {
    Icon { key: Arc<str>, color: u32 },
    Emoji(Arc<str>),
}

impl Glyph {
    pub fn template_default() -> Self {
        Self::Icon {
            key: "notebook-tabs".into(),
            color: 0x9ca3af,
        }
    }

    pub fn folder_default() -> Self {
        Self::Icon {
            key: "folder".into(),
            color: 0x9ca3af,
        }
    }

    pub fn template(raw: &str) -> Self {
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| Self::from_value(&value))
            .unwrap_or_else(Self::template_default)
    }

    pub fn folder(raw: &str) -> Self {
        let mut value = Value::String(raw.into());
        for _ in 0..3 {
            let Value::String(text) = &value else { break };
            let text = text.trim();
            if text.is_empty() {
                return Self::folder_default();
            }
            match serde_json::from_str(text) {
                Ok(next) => value = next,
                Err(_) => return Self::folder_default(),
            }
        }
        let explicit = matches!(value["type"].as_str(), Some("icon" | "emoji"))
            && value["value"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty());
        if explicit {
            Self::from_value(&value).unwrap_or_else(Self::template_default)
        } else {
            Self::folder_default()
        }
    }

    fn from_value(value: &Value) -> Option<Self> {
        let text = value["value"].as_str()?;
        match value["type"].as_str()? {
            "emoji" if !text.trim().is_empty() => Some(Self::Emoji(text.into())),
            "icon" => {
                TEMPLATE_ICONS.iter().find(|(key, _)| *key == text)?;
                let color = value["color"].as_str()?.strip_prefix('#')?;
                (color.len() == 6)
                    .then(|| u32::from_str_radix(color, 16).ok())
                    .flatten()
                    .map(|color| Self::Icon {
                        key: text.into(),
                        color,
                    })
            }
            _ => None,
        }
    }

    pub fn to_json(&self) -> String {
        match self {
            Self::Icon { key, color } => {
                serde_json::json!({"type": "icon", "value": key, "color": format!("#{color:06x}")})
            }
            Self::Emoji(value) => serde_json::json!({"type": "emoji", "value": value}),
        }
        .to_string()
    }

    pub fn render(&self, size: f32) -> AnyElement {
        match self {
            Self::Icon { key, color } => {
                let name = TEMPLATE_ICONS
                    .iter()
                    .find(|(candidate, _)| *candidate == key.as_ref())
                    .map_or("NotebookIcon", |(_, name)| name);
                svg()
                    .path(catalog_icons::path(name))
                    .size(px(size))
                    .flex_shrink_0()
                    .text_color(rgb(*color))
                    .into_any_element()
            }
            Self::Emoji(value) => div()
                .size(px(size))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(size - 2.))
                .line_height(px(size))
                .child(SharedString::from(value.clone()))
                .into_any_element(),
        }
    }
}

pub fn icon(name: &str, size: f32, color: Hsla) -> gpui::Svg {
    svg()
        .path(catalog_icons::path(name))
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

pub fn header_height(cx: &gpui::App) -> gpui::Pixels {
    if cfg!(target_os = "macos") {
        crate::zoom::title_bar_height(cx)
    } else {
        px(46.)
    }
}

pub fn sidebar_header(
    id: &'static str,
    colors: Theme,
    on_back: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &gpui::App,
) -> gpui::Div {
    let go_home = crate::i18n::t_resolved("Go home", cx);
    div()
        .h(header_height(cx))
        .flex_shrink_0()
        .flex()
        .items_center()
        .pr_2()
        .pl(crate::zoom::window_controls_gutter(cx) - px(4.))
        .child(
            div().flex_shrink_0().flex().items_center().child(
                ghost_icon_button(id, "ArrowLeft02Icon", colors)
                    .a11y_button(go_home.text)
                    .a11y_language(go_home.locale)
                    .tab_index(0)
                    .focus_visible(move |style| style.bg(colors.accent))
                    .on_click(on_back),
            ),
        )
        .child(crate::platform::windows::title_area())
        .child(
            div()
                .ml_1()
                .flex_shrink_0()
                .flex()
                .items_center()
                .children(actions),
        )
}

pub fn ghost_icon_button(
    id: impl Into<SharedString>,
    icon_name: &'static str,
    colors: Theme,
) -> Stateful<gpui::Div> {
    let id = id.into();
    div()
        .id(id.clone())
        .group(id.clone())
        .size(px(28.))
        .rounded(radius::FULL)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent))
        .child(
            icon(icon_name, 16., colors.muted_foreground)
                .group_hover(id, |style| style.text_color(colors.foreground)),
        )
}

pub fn sidebar_input(placeholder: impl Into<String>, cx: &mut Context<TextInput>) -> TextInput {
    TextInput::new(placeholder, cx).inline().text_size(px(13.))
}

pub fn search_field(
    input: &gpui::Entity<TextInput>,
    focused: bool,
    has_text: bool,
    colors: Theme,
    on_clear: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    cx: &gpui::App,
) -> gpui::Div {
    let clear = crate::i18n::t_resolved("Clear search", cx);
    div().px_2().child(
        div()
            .h(px(28.))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .rounded(radius::FULL)
            .border_1()
            .border_color(colors.border)
            .bg(if focused {
                colors.accent
            } else {
                colors.accent.opacity(0.5)
            })
            .child(svg_search(colors))
            .child(div().flex_1().min_w_0().child(input.clone()))
            .when(has_text, |view| {
                view.child(
                    div()
                        .id("clear-search")
                        .a11y_button(clear.text)
                        .a11y_language(clear.locale)
                        .size(px(16.))
                        .rounded(radius::FULL)
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(on_clear)
                        .child(icon("XIcon", 16., colors.muted_foreground)),
                )
            }),
    )
}

fn svg_search(colors: Theme) -> gpui::Svg {
    icon("Search01Icon", 16., colors.muted_foreground)
}

pub fn list_rows() -> gpui::Div {
    div().px_2().py_2().flex().flex_col().gap(px(2.))
}

pub fn list_row(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    two_lines: bool,
    colors: Theme,
) -> Stateful<gpui::Div> {
    super::nav_item(id, selected, colors)
        .a11y_row(label, selected)
        .when(two_lines, |row| row.h_auto().py_1().rounded(radius::MD))
}

pub fn row_label(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    colors: Theme,
) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(title.into()))
        .when_some(detail, |label, detail| {
            label.child(
                div()
                    .truncate()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(detail),
            )
        })
}

pub fn section_label(title: impl Into<SharedString>, colors: Theme) -> gpui::Div {
    div()
        .px_2()
        .pt_1()
        .pb_1()
        .text_xs()
        .line_height(px(16.))
        .font(crate::ui::theme::heading_font())
        .text_color(colors.muted_foreground)
        .child(title.into())
}

pub fn empty_list(icon_name: &'static str, message: &'static str, colors: Theme) -> gpui::Div {
    empty_state(
        icon_name,
        div().id("empty-list").a11y_text(message).child(message),
        colors,
    )
}

pub fn empty_results(
    icon_name: &'static str,
    message: crate::i18n::LocalizedText,
    announce: bool,
    colors: Theme,
) -> gpui::Div {
    let label = if announce {
        div()
            .id("empty-results")
            .a11y_status_language(message.text, false, message.locale)
    } else {
        div()
            .id("empty-results-composing")
            .a11y_text(message.text)
            .a11y_language(message.locale)
    };
    empty_state(icon_name, label.child(message.text), colors)
}

fn empty_state(icon_name: &'static str, label: Stateful<gpui::Div>, colors: Theme) -> gpui::Div {
    div()
        .px_3()
        .py_8()
        .flex()
        .flex_col()
        .items_center()
        .text_color(colors.muted_foreground)
        .child(icon(icon_name, 32., colors.muted_foreground.opacity(0.7)).mb_2())
        .child(
            label
                .font(crate::ui::theme::heading_font())
                .text_sm()
                .line_height(px(20.)),
        )
}

pub fn menu_item(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    destructive: bool,
    disabled: bool,
    colors: Theme,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .a11y_menu_item(label)
        .a11y_disabled(disabled)
        .h(px(32.))
        .px_3()
        .rounded(floating::inner_radius(floating::MENU_PADDING))
        .flex()
        .items_center()
        .text_sm()
        .line_height(px(20.))
        .when(destructive, |item| item.text_color(colors.alert_foreground))
        .when_else(
            disabled,
            |item| item.opacity(0.5),
            |item| {
                item.cursor_pointer().hover(|style| {
                    style.bg(if destructive {
                        colors.alert
                    } else {
                        colors.accent
                    })
                })
            },
        )
        .child(label)
}

pub fn step_menu(current: Option<usize>, enabled: &[usize], forward: bool) -> Option<usize> {
    let position = current.and_then(|index| enabled.iter().position(|row| *row == index));
    let next = match position {
        Some(position) if forward => (position + 1) % enabled.len(),
        Some(position) => (position + enabled.len() - 1) % enabled.len(),
        None if forward => 0,
        None => enabled.len().checked_sub(1)?,
    };
    enabled.get(next).copied()
}

pub enum MenuCommand {
    Dismiss,
    Choose(usize),
}

pub struct MenuFocus {
    pub handle: FocusHandle,
    pub selected: Option<usize>,
    previous: Option<FocusHandle>,
    subscriptions: Option<[Subscription; 2]>,
}

const MENU_PAGE: &str = "MenuPage";

#[derive(Default)]
struct HeldEscape {
    down: bool,
    target: Option<FocusHandle>,
    waiting: Option<FocusHandle>,
    focus_out: Option<[Subscription; 2]>,
}

impl Global for HeldEscape {}

impl HeldEscape {
    fn is_down(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|held| held.down)
    }

    fn has_focus(window: &Window, cx: &App) -> bool {
        cx.try_global::<Self>()
            .and_then(|held| held.target.as_ref())
            .is_some_and(|target| target.is_focused(window))
    }

    fn release(window: &mut Window, cx: &mut App) {
        if !Self::is_down(cx) {
            return;
        }
        let held = std::mem::take(cx.default_global::<Self>());
        if let (Some(target), Some(previous)) = (held.target, held.waiting)
            && target.is_focused(window)
        {
            previous.focus(window, cx);
        }
    }
}

pub fn menu_sidebar<E: InteractiveElement>(view: E) -> E {
    view.key_context(MENU_PAGE)
        .capture_key_down(|event, window, cx| {
            if !HeldEscape::is_down(cx) {
                return;
            }
            let waits = cx.global::<HeldEscape>().waiting.is_some();
            let escape = event.keystroke.key == "escape";
            if !HeldEscape::has_focus(window, cx) || waits && !escape {
                HeldEscape::release(window, cx);
            } else if escape {
                cx.stop_propagation();
            }
        })
        .capture_key_up(|event, window, cx| {
            if event.keystroke.key == "escape" {
                HeldEscape::release(window, cx);
            }
        })
}

pub fn menu_page<E: InteractiveElement + ParentElement>(view: E, cx: &App) -> E {
    let target = cx
        .try_global::<HeldEscape>()
        .filter(|held| held.waiting.is_some())
        .and_then(|held| held.target.as_ref());
    menu_sidebar(view).children(target.map(|target| div().absolute().track_focus(target)))
}

impl MenuFocus {
    pub fn new(cx: &App) -> Self {
        Self {
            handle: cx.focus_handle(),
            selected: None,
            previous: None,
            subscriptions: None,
        }
    }

    pub fn open<T: 'static>(
        &mut self,
        dismiss: fn(&mut T, &mut Window, &mut Context<T>),
        window: &mut Window,
        cx: &mut Context<T>,
    ) {
        self.selected = None;
        HeldEscape::release(window, cx);
        if !self.handle.is_focused(window) {
            self.previous = window.focused(cx);
        }
        self.handle = cx.focus_handle();
        self.subscriptions = Some([
            cx.on_blur(&self.handle, window, dismiss),
            cx.observe_window_activation(window, |_, window, cx| {
                if !window.is_window_active() {
                    HeldEscape::release(window, cx);
                }
            }),
        ]);
        self.handle.focus(window, cx);
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut App) {
        if !self.handle.is_focused(window) {
            return;
        }
        let Some(previous) = self.previous.take() else {
            return HeldEscape::release(window, cx);
        };
        previous.focus(window, cx);
        if !HeldEscape::is_down(cx) {
            return;
        }
        let on_page = window
            .context_stack()
            .iter()
            .any(|context| context.contains(MENU_PAGE));
        let waits =
            !on_page && (!previous.is_rendered(window) || previous.contains(&self.handle, window));
        if !on_page && !waits {
            return HeldEscape::release(window, cx);
        }
        let target = if waits {
            cx.focus_handle()
        } else {
            previous.clone()
        };
        target.focus(window, cx);
        let focus_out = [
            window.on_focus_out(&self.handle, cx, |_, window, cx| {
                if !HeldEscape::has_focus(window, cx) {
                    HeldEscape::release(window, cx);
                }
            }),
            window.on_focus_out(&target, cx, |_, window, cx| {
                HeldEscape::release(window, cx);
            }),
        ];
        let held = cx.default_global::<HeldEscape>();
        held.target = Some(target);
        held.waiting = waits.then_some(previous);
        held.focus_out = Some(focus_out);
    }

    pub fn key<T: 'static>(
        &mut self,
        event: &KeyDownEvent,
        items: usize,
        cx: &mut Context<T>,
    ) -> Option<MenuCommand> {
        let command = match event.keystroke.key.as_str() {
            "tab" => Some(MenuCommand::Dismiss),
            _ if event.keystroke.modifiers.modified() => return None,
            "escape" => {
                cx.default_global::<HeldEscape>().down = true;
                Some(MenuCommand::Dismiss)
            }
            key @ ("up" | "down") => {
                let items = (0..items).collect::<Vec<_>>();
                self.selected = step_menu(self.selected, &items, key == "down");
                None
            }
            "enter" => self.selected.map(MenuCommand::Choose),
            _ => return None,
        };
        cx.stop_propagation();
        cx.notify();
        command
    }
}

pub fn context_menu(colors: Theme) -> gpui::Div {
    div()
        .w(px(224.))
        .p_1()
        .rounded(radius::LG)
        .bg(colors.card)
        .border_1()
        .border_color(colors.border)
        .shadow_lg()
}

pub fn context_item(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    colors: Theme,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .a11y_menu_item(label)
        .h(px(30.))
        .px_3()
        .rounded(radius::FULL)
        .flex()
        .items_center()
        .text_sm()
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent))
        .child(label)
}

pub use crate::platform::context_menu::MenuItem;

pub fn native_context_menu<T: 'static>(
    position: gpui::Point<gpui::Pixels>,
    items: &[MenuItem],
    window: &Window,
    cx: &mut Context<T>,
    on_select: impl FnOnce(&mut T, usize, &mut Window, &mut Context<T>) + 'static,
) -> bool {
    let factor = crate::zoom::factor(cx);
    let Some(chosen) = crate::platform::context_menu::show(
        window,
        position.map(|value| value * factor),
        items,
        cx,
    ) else {
        return false;
    };
    let menu = crate::platform::context_menu::NativeMenu::begin(cx);
    cx.spawn_in(window, async move |this, cx| {
        let choice = chosen.await;
        drop(menu);
        if let Ok(Some(row)) = choice {
            let _ = this.update_in(cx, |this, window, cx| {
                if !crate::application::lock::is_gated(cx) {
                    on_select(this, row, window, cx);
                }
            });
        }
    })
    .detach();
    true
}

pub fn drawn_context_menu(
    id: &'static str,
    position: gpui::Point<gpui::Pixels>,
    items: impl IntoIterator<Item = MenuItem>,
    colors: Theme,
    on_select: impl Fn(&usize, &mut Window, &mut gpui::App) + 'static,
    on_dismiss: impl Fn(&(), &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    drawn_menu(
        div().id(id),
        position,
        items,
        None,
        colors,
        on_select,
        on_dismiss,
    )
}

pub fn drawn_menu(
    menu: Stateful<gpui::Div>,
    position: gpui::Point<gpui::Pixels>,
    items: impl IntoIterator<Item = MenuItem>,
    selected: Option<usize>,
    colors: Theme,
    on_select: impl Fn(&usize, &mut Window, &mut gpui::App) + 'static,
    on_dismiss: impl Fn(&(), &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    const ROW_HEIGHT: gpui::Pixels = px(30.);
    let on_select = std::rc::Rc::new(on_select);
    gpui::deferred(
        gpui::anchored().position(position).snap_to_window().child(
            menu.role(gpui::Role::Menu)
                .w(px(224.))
                .p(inset::MENU)
                .rounded(ROW_HEIGHT / 2. + inset::MENU + floating::BORDER)
                .bg(colors.card)
                .border_1()
                .border_color(colors.border)
                .shadow_lg()
                .text_color(colors.popover_foreground)
                .occlude()
                .on_mouse_down_out(move |_, window, cx| on_dismiss(&(), window, cx))
                .children(items.into_iter().enumerate().map(|(index, item)| {
                    let on_select = on_select.clone();
                    let highlight = if item.destructive {
                        colors.alert
                    } else {
                        colors.accent
                    };
                    div()
                        .when(item.separator, |row| {
                            row.child(div().my_1().h(px(1.)).bg(colors.border))
                        })
                        .child(
                            div()
                                .id(index)
                                .a11y_menu_item(item.label.clone())
                                .a11y_disabled(item.disabled)
                                .h(ROW_HEIGHT)
                                .px_3()
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .when(item.destructive, |row| {
                                    row.text_color(colors.alert_foreground)
                                })
                                .when(selected == Some(index), |row| {
                                    row.bg(highlight).aria_active_descendant()
                                })
                                .when_some(item.icon, |row, path| {
                                    row.child(
                                        svg().path(path).size(px(16.)).flex_shrink_0().text_color(
                                            if item.destructive {
                                                colors.alert_foreground
                                            } else {
                                                colors.popover_foreground
                                            },
                                        ),
                                    )
                                })
                                .map(|row| {
                                    if item.disabled {
                                        row.opacity(0.5)
                                    } else {
                                        row.cursor_pointer()
                                            .hover(move |style| style.bg(highlight))
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                on_select(&index, window, cx)
                                            })
                                    }
                                })
                                .child(item.label),
                        )
                })),
        ),
    )
    .with_priority(1)
}

pub trait MenuOwner {
    fn close_menu(&mut self);
}

pub fn scroll_into_view(
    scroll: gpui::ScrollHandle,
    done: impl FnOnce(&mut gpui::App) + 'static,
) -> impl IntoElement {
    gpui::canvas(
        move |bounds, window, cx| {
            window.defer(cx, move |_, cx| {
                scroll.set_offset(scroll.offset() + shift_into_view(bounds, &scroll));
                done(cx);
            });
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_full()
}

fn shift_into_view(bounds: gpui::Bounds<Pixels>, scroll: &gpui::ScrollHandle) -> Point<Pixels> {
    let visible = scroll.bounds();
    let shift = if bounds.top() < visible.top() {
        visible.top() - bounds.top()
    } else {
        (visible.bottom() - bounds.bottom()).min(px(0.))
    };
    gpui::point(px(0.), shift)
}

pub(super) fn keep_in_view(
    scroll: gpui::ScrollHandle,
    seen_at: Rc<Cell<Option<Pixels>>>,
    stepped: bool,
    view: gpui::EntityId,
) -> impl IntoElement {
    gpui::canvas(
        move |bounds, window, cx| {
            let offset = scroll.offset();
            let shift = shift_into_view(bounds, &scroll);
            let in_view = shift.y.abs() < px(0.5);
            let unscrolled = seen_at
                .get()
                .is_some_and(|seen| seen.max(-scroll.max_offset().y) == offset.y);
            if !in_view && (stepped || unscrolled) {
                window.defer(cx, move |_, cx| {
                    scroll.set_offset(offset + shift);
                    cx.notify(view);
                });
            }
            seen_at.set(in_view.then_some(offset.y));
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_full()
}

pub fn dropdown<T: MenuOwner + 'static>(
    corner: gpui::Anchor,
    (label, locale): (String, &'static str),
    menu: gpui::Div,
    cx: &mut Context<T>,
) -> AnyElement {
    div()
        .absolute()
        .top(px(32.))
        .right_0()
        .child(gpui::deferred(
            gpui::anchored().anchor(corner).snap_to_window().child(
                menu.id("dropdown")
                    .a11y_group(gpui::Role::Menu, label)
                    .a11y_language(locale)
                    .occlude()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down_out(cx.listener(|this: &mut T, _, _, cx| {
                        this.close_menu();
                        cx.notify();
                    })),
            ),
        ))
        .into_any_element()
}

pub fn popover<T: MenuOwner + 'static>(content: AnyElement, cx: &mut Context<T>) -> AnyElement {
    div()
        .absolute()
        .top(px(34.))
        .left_0()
        .child(gpui::deferred(
            gpui::anchored().snap_to_window().child(
                div()
                    .id("popover")
                    .role(gpui::Role::Dialog)
                    .occlude()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down_out(cx.listener(|this: &mut T, _, _, cx| {
                        this.close_menu();
                        cx.notify();
                    }))
                    .child(content),
            ),
        ))
        .into_any_element()
}

pub fn modal(window: &Window, content: AnyElement) -> AnyElement {
    gpui::deferred(
        gpui::anchored()
            .position(gpui::point(px(0.), px(0.)))
            .child(
                div()
                    .id("modal")
                    .w(window.viewport_size().width)
                    .h(window.viewport_size().height)
                    .occlude()
                    .bg(gpui::rgba(0x00000066))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(content),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

pub fn glass_dialog(colors: Theme) -> Stateful<gpui::Div> {
    div()
        .id("glass-dialog")
        .role(gpui::Role::Dialog)
        .w(px(320.))
        .p_5()
        .rounded(radius::XL)
        .flex()
        .flex_col()
        .gap_4()
        .border_1()
        .border_color(colors.border)
        .bg(colors.card)
        .shadow(vec![gpui::BoxShadow {
            color: gpui::hsla(0., 0., 0., 0.32),
            offset: gpui::point(px(0.), px(24.)),
            blur_radius: px(70.),
            spread_radius: px(0.),
            inset: false,
        }])
        .occlude()
}

pub fn dialog_button(
    id: &'static str,
    label: &'static str,
    destructive: bool,
    colors: Theme,
) -> Button {
    let variant = match (id, destructive) {
        ("dialog-cancel", _) => ButtonVariant::Outline,
        (_, true) => ButtonVariant::Destructive,
        _ => ButtonVariant::Primary,
    };
    Button::new(id, variant, &colors)
        .debug_selector(|| id.into())
        .a11y_button(label)
        .child(div().debug_selector(|| format!("{id}-label")).child(label))
}

pub fn share_button(id: &'static str, colors: Theme, cx: &gpui::App) -> Stateful<gpui::Div> {
    let share = crate::i18n::t_resolved("Share", cx);
    div()
        .id(id)
        .a11y_button(share.text)
        .a11y_language(share.locale)
        .group(id)
        .h(BUTTON_HEIGHT)
        .px_3()
        .rounded(radius::FULL)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .text_xs()
        .line_height(px(16.))
        .font_weight(crate::ui::theme::MEDIUM)
        .text_color(colors.muted_foreground)
        .cursor_pointer()
        .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
        .child(
            icon("Share08Icon", 16., colors.muted_foreground)
                .group_hover(id, |style| style.text_color(colors.foreground)),
        )
        .child(share.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_icons_normalize_like_shipping() {
        assert_eq!(
            Glyph::template(r##"{"type":"icon","value":"rocket","color":"#5B67D8"}"##),
            Glyph::Icon {
                key: "rocket".into(),
                color: 0x5b67d8
            }
        );
        assert_eq!(
            Glyph::template(r#"{"type":"emoji","value":"🚀"}"#),
            Glyph::Emoji("🚀".into())
        );
        for raw in [
            r##"{"type":"icon","value":"unknown","color":"#000000"}"##,
            r#"{"type":"icon","value":"rocket","color":"red"}"#,
            r#"{"type":"emoji","value":"  "}"#,
            "{broken",
        ] {
            assert_eq!(Glyph::template(raw), Glyph::template_default());
        }
        let nested = serde_json::to_string(r#"{"type":"emoji","value":"📁"}"#).unwrap();
        assert_eq!(Glyph::folder(&nested), Glyph::Emoji("📁".into()));
        assert_eq!(Glyph::folder(""), Glyph::folder_default());
        assert_eq!(
            Glyph::folder(r#"{"type":"other"}"#),
            Glyph::folder_default()
        );
        assert_eq!(
            Glyph::folder(r##"{"type":"icon","value":"nope","color":"#000000"}"##),
            Glyph::template_default()
        );
        let icon = Glyph::Icon {
            key: "folder".into(),
            color: 0x4ab883,
        };
        assert_eq!(Glyph::folder(&icon.to_json()), icon);
    }
}
