use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Div, ElementId, Entity, FocusHandle,
    KeyDownEvent, MouseDownEvent, Pixels, SharedString, Size, Stateful, Window, canvas, deferred,
    div, point, prelude::*, px, svg,
};

use crate::ui::a11y::Accessible;
use crate::ui::components::{BUTTON_HEIGHT, Button, ButtonVariant, floating};
use crate::ui::input::TextInput;
use crate::ui::theme::{Theme, inset, radius};
use crate::ui::wrapped_text::wrapped_text;

pub const CONTROL_WIDTH: f32 = 192.;

const SWITCH_HIT_INSET: f32 = 8.;

pub type Handler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
pub type PressHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;
pub type RowToggle = (&'static str, Handler);

pub fn page_title(title: impl Into<SharedString>) -> Stateful<Div> {
    let title = title.into();
    div()
        .id(SharedString::from(format!("page-title:{title}")))
        .a11y_heading(title.clone(), 1)
        .min_w_0()
        .text_size(px(20.))
        .line_height(px(28.))
        .font(crate::ui::theme::heading_font())
        .child(div().truncate().m(px(-8.)).p(px(8.)).child(title))
}

pub fn section_title(title: crate::i18n::LocalizedText) -> Stateful<Div> {
    div()
        .id(SharedString::from(format!("section-title:{}", title.text)))
        .a11y_heading(title.text, 2)
        .a11y_language(title.locale)
        .text_size(px(16.))
        .line_height(px(24.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(title.text)
}

pub fn description(text: impl Into<SharedString>, colors: &Theme) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(SharedString::from(format!("description:{text}")))
        .a11y_text(text.clone())
        .text_xs()
        .line_height(px(16.))
        .text_color(colors.muted_foreground)
        .child(text)
}

pub fn setting_row(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    fixed: bool,
    control: impl IntoElement,
    colors: &Theme,
) -> Stateful<Div> {
    locked_setting_row(title, detail, None, fixed, control, colors)
}

pub fn locked_setting_row(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    lock: Option<crate::i18n::LocalizedText>,
    fixed: bool,
    control: impl IntoElement,
    colors: &Theme,
) -> Stateful<Div> {
    let title = title.into();
    let has_detail = detail.is_some();
    let lock_id = SharedString::from(format!("lock:{title}"));
    div()
        .id(SharedString::from(format!("setting:{title}")))
        .a11y_group(gpui::Role::Group, title.clone())
        .when_some(detail.clone(), |view, detail| view.aria_description(detail))
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .flex_wrap()
        .gap_y_3()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .min_w(px(CONTROL_WIDTH / 2.))
                .child(
                    div()
                        .when(has_detail || lock.is_some(), |view| view.mb_1())
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(title),
                )
                .when_some(detail, |view, detail| {
                    view.child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    )
                })
                .when_some(lock, |view, lock| {
                    view.child(
                        lock_note(lock_id, lock, colors).when(has_detail, |view| view.mt_1()),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .when(fixed, |view| view.w(px(CONTROL_WIDTH)).min_w_0())
                .when(!fixed, |view| view.flex_shrink_0())
                .child(control),
        )
}

pub fn settings_group(
    id: impl Into<ElementId>,
    rows: impl IntoIterator<Item = (AnyElement, Option<RowToggle>)>,
    colors: &Theme,
) -> Stateful<Div> {
    let rows: Vec<_> = rows.into_iter().collect();
    let last = rows.len().saturating_sub(1);
    let corner = radius::nested(radius::GROUP, px(1.));
    let (divider, hover, pressed) = (colors.border, colors.muted.opacity(0.5), colors.muted);
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .rounded(radius::GROUP)
        .border_1()
        .border_color(colors.border)
        .overflow_hidden()
        .children(
            rows.into_iter()
                .enumerate()
                .map(move |(index, (row, toggle))| {
                    let id = toggle.as_ref().map_or_else(
                        || ElementId::from(("settings-row", index)),
                        |(key, _)| ElementId::from(*key),
                    );
                    div()
                        .id(id)
                        .w_full()
                        .min_w_0()
                        .min_h(px(56.))
                        .p_4()
                        .flex()
                        .items_center()
                        .when(index > 0, |view| {
                            view.border_t_1().border_color(divider).pt(px(15.))
                        })
                        .when(index == 0, |view| view.rounded_t(corner))
                        .when(index == last, |view| view.rounded_b(corner))
                        .child(row)
                        .when_some(toggle, |view, (_, toggle)| {
                            view.cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .active(move |style| style.bg(pressed))
                                .on_click(toggle)
                        })
                }),
        )
}

pub fn lock_note(
    id: impl Into<ElementId>,
    lock: crate::i18n::LocalizedText,
    colors: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .a11y_text(lock.text)
        .a11y_language(lock.locale)
        .flex()
        .items_center()
        .gap_1()
        .text_xs()
        .line_height(px(16.))
        .text_color(colors.muted_foreground)
        .child(icon(
            "product/LockPasswordIcon.svg",
            12.,
            colors.muted_foreground,
        ))
        .child(div().min_w_0().child(wrapped_text(lock.text)))
}

pub fn lock_banner(text: impl Into<SharedString>, colors: &Theme) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(SharedString::from(format!("lock-banner:{text}")))
        .a11y_text(text.clone())
        .flex()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded(radius::LG)
        .border_1()
        .border_color(colors.border)
        .bg(colors.muted)
        .text_sm()
        .line_height(px(20.))
        .child(icon("product/LockPasswordIcon.svg", 14., colors.muted_foreground).mt(px(3.)))
        .child(div().flex_1().min_w_0().child(text))
}

pub fn nested(colors: &Theme) -> Div {
    div()
        .ml_3()
        .pl_4()
        .border_l_2()
        .border_color(colors.muted)
        .flex()
        .flex_col()
        .gap_4()
}

const DISCLOSURE_ICON_SIZE: f32 = 14.;
const DISCLOSURE_GAP: f32 = 6.;

pub fn disclosure_section(toggle: AnyElement, content: Option<Div>) -> Div {
    div()
        .mt_2()
        .flex()
        .flex_col()
        .gap_2()
        .child(toggle)
        .children(content.map(|view| view.pl(px(DISCLOSURE_ICON_SIZE + DISCLOSURE_GAP))))
}

pub fn disclosure(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    colors: &Theme,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_button(label.clone())
        .aria_expanded(open)
        .flex()
        .items_center()
        .gap(px(DISCLOSURE_GAP))
        .py(px(6.))
        .cursor_pointer()
        .text_sm()
        .font_weight(crate::ui::theme::MEDIUM)
        .text_color(colors.muted_foreground)
        .hover(|style| style.text_color(colors.foreground))
        .on_click(on_toggle)
        .a11y_press_when_uncovered()
        .child(icon(
            if open {
                "product/ArrowDown01Icon.svg"
            } else {
                "product/ArrowRight01Icon.svg"
            },
            DISCLOSURE_ICON_SIZE,
            colors.muted_foreground,
        ))
        .child(label)
}

fn switch_colors(
    checked: bool,
    enabled: bool,
    colors: &Theme,
) -> (gpui::Hsla, gpui::Hsla, gpui::Hsla) {
    let muted = colors.muted_foreground;
    match (checked, enabled) {
        (true, true) => (colors.primary, colors.primary, colors.primary_foreground),
        (true, false) => (muted, muted, colors.primary_foreground),
        (false, true) => (
            colors.muted,
            muted,
            muted.blend(colors.foreground.opacity(0.35)),
        ),
        (false, false) => (colors.muted, muted, muted),
    }
}

pub fn switch(
    id: impl Into<ElementId>,
    checked: bool,
    enabled: bool,
    colors: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (track, border, thumb) = switch_colors(checked, enabled, colors);
    let focus = colors.accent;
    div()
        .id(id)
        .role(gpui::Role::Switch)
        .aria_toggled(crate::ui::a11y::toggled(checked))
        .a11y_disabled(!enabled)
        .flex_shrink_0()
        .m(px(-SWITCH_HIT_INSET))
        .p(px(SWITCH_HIT_INSET))
        .rounded(radius::FULL)
        .child(
            div()
                .w(px(32.))
                .h(px(18.))
                .p(px(1.))
                .flex()
                .items_center()
                .rounded(radius::FULL)
                .border_1()
                .border_color(border)
                .bg(track)
                .when(checked, |view| view.justify_end())
                .child(div().size(px(14.)).rounded(radius::FULL).bg(thumb)),
        )
        .when(enabled, |view| {
            view.tab_index(0)
                .cursor_pointer()
                .focus_visible(move |style| style.bg(focus))
                .on_click(move |event, window, cx| {
                    on_click(event, window, cx);
                    cx.stop_propagation();
                })
        })
}

pub fn outline_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<Handler>,
) -> Button {
    Button::new(id, ButtonVariant::Outline, colors)
        .label(label)
        .a11y_disabled(!enabled)
        .disabled(!enabled)
        .when_some(on_click.filter(|_| enabled), |button, on_click| {
            button.tab_index(0).on_click(on_click)
        })
}

pub fn wrapping_label<E: Accessible + Styled + ParentElement>(
    button: E,
    label: impl Into<SharedString>,
) -> E {
    let label = label.into();
    button
        .a11y_button(label.clone())
        .h_auto()
        .min_h(BUTTON_HEIGHT)
        .min_w_0()
        .max_w_full()
        .flex_shrink_1()
        .py_1()
        .whitespace_normal()
        .child(div().min_w_0().text_center().child(wrapped_text(label)))
}

pub fn wrapping_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<Handler>,
) -> Button {
    wrapping_label(Button::new(id, ButtonVariant::Outline, colors), label)
        .a11y_disabled(!enabled)
        .disabled(!enabled)
        .when_some(on_click.filter(|_| enabled), |button, on_click| {
            button.tab_index(0).on_click(on_click)
        })
}

pub fn text_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<Handler>,
) -> Button {
    Button::new(id, ButtonVariant::Muted, colors)
        .label(label)
        .a11y_disabled(!enabled)
        .disabled(!enabled)
        .when_some(on_click.filter(|_| enabled), |button, on_click| {
            button.tab_index(0).on_click(on_click)
        })
}

pub fn search_field(focused: bool, input: impl IntoElement, colors: &Theme) -> Div {
    div()
        .h(px(32.))
        .px_3()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .border_1()
        .text_sm()
        .when_else(
            focused,
            |field| field.border_color(colors.input).bg(colors.card),
            |field| {
                field
                    .border_color(gpui::transparent_black())
                    .bg(colors.foreground.opacity(0.05))
            },
        )
        .child(icon(
            "Search01Icon.svg",
            16.,
            if focused {
                colors.foreground
            } else {
                colors.muted_foreground.opacity(0.7)
            },
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(px(20.))
                .line_height(px(20.))
                .flex()
                .items_center()
                .when(!focused, |input| input.opacity(0.7))
                .child(input),
        )
}

pub fn localized_input(input: &Entity<TextInput>, locale: &'static str) -> impl IntoElement {
    crate::i18n::locale_scope(("input-locale", input.entity_id()), locale, input.clone())
}

pub fn icon(path: &'static str, size: f32, color: gpui::Hsla) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

const SELECT_HEIGHT: Pixels = px(32.);

pub fn select_value(label: Option<SharedString>, placeholder: &'static str, colors: &Theme) -> Div {
    let empty = label.is_none();
    div()
        .pl_3()
        .pr(px(10.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .text_sm()
        .child(
            div()
                .min_w_0()
                .truncate()
                .when(empty, |view| view.text_color(colors.muted_foreground))
                .child(label.unwrap_or_else(|| placeholder.into())),
        )
        .child(icon("ArrowDown01Icon.svg", 16., colors.muted_foreground))
}

pub fn select_trigger(
    id: impl Into<ElementId>,
    label: Option<SharedString>,
    placeholder: &'static str,
    enabled: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let value = label.clone().unwrap_or_else(|| placeholder.into());
    select_value(label, placeholder, colors)
        .id(id)
        .role(gpui::Role::ComboBox)
        .aria_value(value)
        .a11y_disabled(!enabled)
        .w_full()
        .h(SELECT_HEIGHT)
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.input)
        .bg(colors.card)
        .when(!enabled, |view| view.opacity(0.5))
        .when(enabled, |view| {
            let focus = colors.accent;
            view.tab_index(0)
                .cursor_pointer()
                .focus_visible(move |style| style.bg(focus))
        })
}

struct DropdownState {
    trigger: Bounds<Pixels>,
    focus: FocusHandle,
    restore: Option<Option<FocusHandle>>,
}

impl DropdownState {
    fn new<T>(_: &mut Window, cx: &mut Context<T>) -> Self {
        Self {
            trigger: Bounds::default(),
            focus: cx.focus_handle(),
            restore: None,
        }
    }
}

const WINDOW_MARGIN: Pixels = px(8.);
pub const SEARCH_HEIGHT: Pixels = px(36.);
pub const OPTIONS_HEIGHT: Pixels = px(250.);

pub fn options_height(count: usize) -> Pixels {
    (px(35.) * count.max(1)).min(OPTIONS_HEIGHT)
}

#[derive(Clone, Copy)]
pub struct Connection {
    above: bool,
    trigger: Size<Pixels>,
    max_width: Pixels,
    room: Pixels,
}

pub fn connection(
    id: impl Into<ElementId>,
    content: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Connection {
    let trigger = window
        .use_keyed_state(id, cx, DropdownState::new)
        .read(cx)
        .trigger;
    let margin = WINDOW_MARGIN + window.client_inset().unwrap_or_default();
    let viewport = window.viewport_size();
    let below = viewport.height - margin - trigger.top();
    let over = trigger.bottom() - margin;
    let height = trigger.size.height + px(9.) + content;
    let above = below < height.min(over);
    Connection {
        above,
        trigger: trigger.size,
        max_width: viewport.width - margin * 2.,
        room: if above { over } else { below },
    }
}

impl Connection {
    pub fn placement(self, end: bool) -> Placement {
        Placement::Over {
            above: self.above,
            end,
        }
    }
}

pub fn connected_panel(
    connection: Connection,
    value: Div,
    search: Option<AnyElement>,
    colors: &Theme,
    close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let line = || div().flex_shrink_0().h(px(1.)).bg(colors.border);
    menu_panel(colors)
        .mt_0()
        .min_w(connection.trigger.width)
        .max_w(connection.max_width)
        .max_h(connection.room)
        .rounded((connection.trigger.height / 2.).min(radius::WRAPPING_FIELD))
        .when(connection.above, |view| view.flex_col_reverse())
        .child(
            value
                .flex_shrink_0()
                .h(connection.trigger.height - floating::BORDER * 2.)
                .mx(-inset::MENU)
                .when_else(
                    connection.above,
                    |view| view.mb(-inset::MENU),
                    |view| view.mt(-inset::MENU),
                )
                .cursor_pointer()
                .on_any_mouse_down(close),
        )
        .when_some(search, |view, search| {
            view.child(line()).child(
                div()
                    .flex_shrink_0()
                    .h(SEARCH_HEIGHT - px(1.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .child(icon("Search01Icon.svg", 16., colors.muted_foreground))
                    .child(div().flex_1().h(px(20.)).child(search)),
            )
        })
        .child(line().when_else(
            connection.above,
            |view| view.mt(inset::MENU),
            |view| view.mb(inset::MENU),
        ))
}

pub fn no_options(text: crate::i18n::LocalizedText, colors: &Theme) -> Stateful<Div> {
    div()
        .id("no-results")
        .a11y_text(text.text)
        .a11y_language(text.locale)
        .px_2()
        .py(px(6.))
        .text_sm()
        .text_color(colors.muted_foreground)
        .child(text.text)
}

pub fn options_list(
    id: impl Into<ElementId>,
    options: Vec<AnyElement>,
    colors: &Theme,
    cx: &App,
) -> Stateful<Div> {
    let empty = options.is_empty();
    div()
        .id(id)
        .max_h(OPTIONS_HEIGHT)
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .when(empty, |view| {
            let no_results = crate::i18n::t_resolved("No results found.", cx);
            view.child(no_options(no_results, colors))
        })
        .children(options)
}

#[derive(Clone, Copy)]
pub enum Placement {
    BelowStart,
    BelowEnd,
    Over { above: bool, end: bool },
}

pub fn place(placement: Placement, priority: usize, content: impl IntoElement) -> Div {
    let (above, end) = match placement {
        Placement::BelowStart => (false, false),
        Placement::BelowEnd => (false, true),
        Placement::Over { above, end } => (above, end),
    };
    div()
        .absolute()
        .map(|view| match placement {
            Placement::Over { above: true, .. } => view.bottom_0(),
            Placement::Over { .. } => view.top_0(),
            _ => view.top_full(),
        })
        .when_else(end, |view| view.right_0(), |view| view.left_0())
        .child(
            deferred(
                gpui::anchored()
                    .anchor(match (above, end) {
                        (false, false) => gpui::Anchor::TopLeft,
                        (false, true) => gpui::Anchor::TopRight,
                        (true, false) => gpui::Anchor::BottomLeft,
                        (true, true) => gpui::Anchor::BottomRight,
                    })
                    .snap_to_window_with_margin(WINDOW_MARGIN)
                    .child(content),
            )
            .with_priority(priority),
        )
}

pub fn measure_trigger(
    id: impl Into<ElementId>,
    open: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Canvas<()> {
    let state = window.use_keyed_state(id, cx, DropdownState::new);
    canvas(
        move |bounds, _, cx| {
            state.update(cx, |state, cx| {
                if state.trigger != bounds {
                    state.trigger = bounds;
                    if open {
                        cx.notify();
                    }
                }
            })
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

pub fn dropdown<T: 'static>(
    id: impl Into<ElementId>,
    menu: Option<impl IntoElement>,
    align_end: bool,
    close: impl Fn(&mut T) + 'static,
    window: &mut Window,
    cx: &mut Context<T>,
) -> AnyElement {
    dropdown_focusing(id, menu, align_end, None, close, window, cx)
}

pub fn dropdown_focusing<T: 'static>(
    id: impl Into<ElementId>,
    menu: Option<impl IntoElement>,
    align_end: bool,
    initial: Option<FocusHandle>,
    close: impl Fn(&mut T) + 'static,
    window: &mut Window,
    cx: &mut Context<T>,
) -> AnyElement {
    let placement = if align_end {
        Placement::BelowEnd
    } else {
        Placement::BelowStart
    };
    placed_dropdown(id, menu, placement, initial, close, window, cx)
}

pub fn connected_dropdown<T: 'static>(
    id: impl Into<ElementId>,
    content: Option<Pixels>,
    panel: impl FnOnce(Connection, PressHandler, &mut Context<T>) -> Stateful<Div>,
    initial: Option<FocusHandle>,
    close: impl Fn(&mut T) + 'static,
    window: &mut Window,
    cx: &mut Context<T>,
) -> AnyElement {
    let id = id.into();
    let close = Rc::new(close);
    let connection = content.map(|content| connection(id.clone(), content, window, cx));
    let menu = connection.map(|connection| {
        let close = close.clone();
        let press = cx.listener(move |this, _: &MouseDownEvent, _, cx| {
            close(this);
            cx.stop_propagation();
            cx.notify();
        });
        panel(connection, Box::new(press), cx)
    });
    let placement = connection.map_or(Placement::BelowEnd, |connection| connection.placement(true));
    placed_dropdown(
        id,
        menu,
        placement,
        initial,
        move |this| close(this),
        window,
        cx,
    )
}

fn placed_dropdown<T: 'static>(
    id: impl Into<ElementId>,
    menu: Option<impl IntoElement>,
    placement: Placement,
    initial: Option<FocusHandle>,
    close: impl Fn(&mut T) + 'static,
    window: &mut Window,
    cx: &mut Context<T>,
) -> AnyElement {
    let id = id.into();
    let state = window.use_keyed_state(id.clone(), cx, DropdownState::new);
    let open = menu.is_some();
    let measure = measure_trigger(id, open, window, cx);
    let previous = window.focused(cx);
    let (focus, trigger, opening, closing) = state.update(cx, |state, _| {
        let opening = open && state.restore.is_none();
        if opening {
            state.restore = Some(previous);
        }
        let closing = if open { None } else { state.restore.take() };
        (state.focus.clone(), state.trigger, opening, closing)
    });
    if opening {
        let target = initial.unwrap_or_else(|| focus.clone());
        let focus = focus.clone();
        window.defer(cx, move |window, cx| {
            if !focus.contains_focused(window, cx) {
                target.focus(window, cx);
            }
        });
    }
    if let Some(previous) = closing.filter(|_| focus.contains_focused(window, cx)) {
        window.defer(cx, move |window, cx| match previous {
            Some(previous) => previous.focus(window, cx),
            None => window.blur(cx),
        });
    }
    let close = Rc::new(close);
    let menu = menu.map(|menu| {
        let backdrop = {
            let close = close.clone();
            backdrop(move |this| close(this), window, cx)
        };
        let on_key = cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                close(this);
                cx.stop_propagation();
                cx.notify();
            }
        });
        (
            backdrop,
            place(
                placement,
                1,
                div()
                    .id("dropdown")
                    .track_focus(&focus)
                    .min_w(trigger.size.width)
                    .on_key_down(on_key)
                    .child(menu),
            ),
        )
    });
    div()
        .absolute()
        .inset_0()
        .child(measure)
        .when_some(menu, |view, (backdrop, menu)| {
            view.child(backdrop).child(menu)
        })
        .into_any_element()
}

pub fn backdrop<T: 'static>(
    close: impl Fn(&mut T) + 'static,
    window: &Window,
    cx: &mut Context<T>,
) -> gpui::Deferred {
    let viewport = window.viewport_size();
    deferred(
        gpui::anchored().position(point(px(0.), px(0.))).child(
            div()
                .id("menu-backdrop")
                .w(viewport.width)
                .h(viewport.height)
                .occlude()
                .on_any_mouse_down(cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    close(this);
                    cx.stop_propagation();
                    cx.notify();
                })),
        ),
    )
    .with_priority(1)
}

pub fn menu_panel(colors: &Theme) -> Stateful<Div> {
    div()
        .id("menu-panel")
        .role(gpui::Role::ListBox)
        .mt_1()
        .p_1()
        .flex()
        .flex_col()
        .rounded(radius::LG)
        .border_1()
        .border_color(colors.border)
        .bg(colors.popover)
        .text_color(colors.popover_foreground)
        .shadow_md()
        .occlude()
}

pub fn select_item(
    id: impl Into<ElementId>,
    label: SharedString,
    selected: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let hover = colors.accent;
    div()
        .id(id)
        .a11y_option(label, selected)
        .relative()
        .w_full()
        .py(px(6.))
        .pl_2()
        .pr_8()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_sm()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .when(selected, |view| {
            view.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(6.))
                    .flex()
                    .items_center()
                    .child(icon("product/CheckIcon.svg", 16., colors.foreground)),
            )
        })
}

pub fn menu_item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    detail: Option<SharedString>,
    selected: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    select_item(id, option_name(&label, &detail), selected, colors)
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when_some(detail, |view, detail| {
            view.child(
                div()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(detail),
            )
        })
}

pub fn command_item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    detail: Option<SharedString>,
    selected: bool,
    colors: &Theme,
) -> Stateful<Div> {
    let hover = colors.accent;
    let label = label.into();
    div()
        .id(id)
        .a11y_option(option_name(&label, &detail), selected)
        .w_full()
        .py(px(6.))
        .pl_2()
        .pr(px(6.))
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_sm()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when_some(detail, |view, detail| {
            view.child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(detail),
            )
        })
        .when(selected, |view| {
            view.child(icon("product/CheckIcon.svg", 16., colors.foreground))
        })
}

fn option_name(label: &SharedString, detail: &Option<SharedString>) -> SharedString {
    match detail {
        Some(detail) => format!("{label}, {detail}").into(),
        None => label.clone(),
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};

    use super::*;

    #[test]
    fn switch_boundaries_and_thumbs_stay_visible_on_settings_surfaces() {
        fn luminance(color: gpui::Hsla) -> f32 {
            let rgb = color.to_rgb();
            let linear = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
        }
        let contrast = |a, b| {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for colors in [Theme::light(), Theme::dark()] {
            for enabled in [true, false] {
                let (on, _, _) = switch_colors(true, enabled, &colors);
                let (off, _, _) = switch_colors(false, enabled, &colors);
                assert!(contrast(on, off) >= 3.);
                for checked in [true, false] {
                    let (track, border, thumb) = switch_colors(checked, enabled, &colors);
                    assert!(contrast(thumb, track) >= 3.);
                    assert!(contrast(border, colors.card) >= 3.);
                    assert!(contrast(border, colors.background) >= 3.);
                }
            }
        }
    }

    struct Toggles {
        on: [bool; 2],
    }

    impl Render for Toggles {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let colors = crate::ui::theme::theme(window);
            div().p_4().flex().gap_4().children((0..2).map(|index| {
                switch(
                    ("toggle", index),
                    self.on[index],
                    true,
                    &colors,
                    cx.listener(move |this, _, _, cx| {
                        this.on[index] = !this.on[index];
                        cx.notify();
                    }),
                )
            }))
        }
    }

    #[gpui::test]
    fn a_switch_is_reached_with_tab_and_toggled_with_space(cx: &mut TestAppContext) {
        let (toggles, cx) = cx.add_window_view(|_, _| Toggles { on: [false; 2] });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| {
            window.focus_next(cx);
            window.focus_next(cx);
        });
        let space = gpui::Keystroke::parse("space").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: space.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke: space });
        assert_eq!(
            toggles.read_with(cx, |toggles, _| toggles.on),
            [false, true]
        );
    }

    struct Group {
        on: bool,
        toggles: usize,
    }

    impl Render for Group {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let colors = crate::ui::theme::theme(window);
            let flip = |this: &mut Self, cx: &mut Context<Self>| {
                this.on = !this.on;
                this.toggles += 1;
                cx.notify();
            };
            let row = setting_row(
                "Show indicator",
                None,
                false,
                switch(
                    "indicator",
                    self.on,
                    true,
                    &colors,
                    cx.listener(move |this, _, _, cx| flip(this, cx)),
                ),
                &colors,
            )
            .into_any_element();
            let toggle: Handler = Box::new(cx.listener(move |this, _, _, cx| flip(this, cx)));
            div().w(px(400.)).child(settings_group(
                "group",
                [(row, Some(("indicator", toggle)))],
                &colors,
            ))
        }
    }

    #[gpui::test]
    fn a_settings_row_toggles_its_switch_once_from_padding_switch_or_keyboard(
        cx: &mut TestAppContext,
    ) {
        let (group, cx) = cx.add_window_view(|_, _| Group {
            on: false,
            toggles: 0,
        });
        let state = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            group.read_with(cx, |group, _| (group.on, group.toggles))
        };
        state(cx);
        cx.simulate_click(point(px(40.), px(28.)), Modifiers::none());
        assert_eq!(state(cx), (true, 1), "the row padding toggles the switch");
        cx.simulate_click(point(px(366.), px(28.)), Modifiers::none());
        assert_eq!(state(cx), (false, 2), "the switch toggles once, not twice");
        cx.update(|window, cx| window.focus_next(cx));
        let space = gpui::Keystroke::parse("space").unwrap();
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: space.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui::KeyUpEvent { keystroke: space });
        assert_eq!(
            state(cx),
            (true, 3),
            "Space toggles the focused switch once"
        );
    }

    struct Picker {
        open: bool,
        field: FocusHandle,
        search: FocusHandle,
    }

    impl Render for Picker {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let colors = crate::ui::theme::theme(window);
            div()
                .size_full()
                .child(
                    div()
                        .relative()
                        .w(px(160.))
                        .h(px(36.))
                        .child(div().id("trigger").size_full().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.open = !this.open;
                                cx.notify();
                            },
                        )))
                        .child(dropdown_focusing(
                            "menu",
                            self.open.then(|| {
                                menu_panel(&colors)
                                    .child(div().h(px(20.)).track_focus(&self.search))
                                    .child(menu_item("item", "Item", None, false, &colors))
                            }),
                            false,
                            Some(self.search.clone()),
                            |this: &mut Self| this.open = false,
                            window,
                            cx,
                        )),
                )
                .child(div().h(px(20.)).track_focus(&self.field))
        }
    }

    #[gpui::test]
    fn an_open_dropdown_closes_on_escape_and_on_a_press_outside(cx: &mut TestAppContext) {
        let (picker, cx) = cx.add_window_view(|_, cx| Picker {
            open: false,
            field: cx.focus_handle(),
            search: cx.focus_handle(),
        });
        let open = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| picker.open)
        };
        let focused = |handle: fn(&Picker) -> &FocusHandle, cx: &mut VisualTestContext| {
            let handle = picker.read_with(cx, |picker, _| handle(picker).clone());
            cx.update(|window, _| handle.is_focused(window))
        };
        let field = picker.read_with(cx, |picker, _| picker.field.clone());
        cx.update(|window, cx| field.focus(window, cx));
        cx.simulate_click(point(px(20.), px(18.)), Modifiers::none());
        assert!(open(cx));
        assert!(
            focused(|picker| &picker.search, cx),
            "the search field takes focus"
        );
        cx.simulate_keystrokes("escape");
        assert!(!open(cx), "Escape closes the menu");
        assert!(
            focused(|picker| &picker.field, cx),
            "focus goes back to the field that had it"
        );
        cx.simulate_click(point(px(20.), px(18.)), Modifiers::none());
        assert!(open(cx));
        cx.simulate_mouse_down(
            point(px(400.), px(300.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(!open(cx), "a press outside closes the menu");
    }
}
