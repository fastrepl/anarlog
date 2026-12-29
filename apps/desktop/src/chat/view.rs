use std::{
    f32::consts::{PI, TAU},
    time::Duration,
};

use chrono::Utc;
use gpui::{
    Animation, AnimationExt, AnyElement, App, Background, Bounds, BoxShadow, Context, Div, Entity,
    HitboxBehavior, Hsla, KeyDownEvent, MouseButton, Pixels, Render, SharedString, Stateful, Svg,
    Transformation, Window, anchored, canvas, deferred, div, linear_color_stop, linear_gradient,
    percentage, point, prelude::*, px, rgb, rgba, svg,
};

use super::{
    ChatView, Entry, Phase, markdown, state,
    store::Display,
    voice::{self, VoicePhase},
};
use crate::ui::a11y::Accessible;
use crate::{
    chat::state::{ChatEvent, ChatMode},
    meeting::widgets::dancing_bars,
    ui::{
        components::floating,
        theme::{Theme, is_dark, monospace_font, radius, theme},
    },
    workspace::navigation::Route,
};

const CTA_MAX_WIDTH: f32 = 640.;
const CTA_MARGIN: f32 = 16.;
const NOTE_INSET: f32 = 12.;
const FIELD_HEIGHT: f32 = 40.;
const SINGLE_LINE_BUBBLE_MAX_HEIGHT: f32 = 44.;
const PANEL_INSET: f32 = 5.;
const FLOATING_MAX_WIDTH: f32 = CTA_MAX_WIDTH + 2. * PANEL_INSET;
const PANEL_BOTTOM_RADIUS: f32 = FIELD_HEIGHT / 2. + PANEL_INSET;
const FLOATING_BOTTOM: f32 = 12.;
const DRAFT_INSETS: f32 = 33.;
const DRAFT_ACTIONS: f32 = 74.;
const MIN_DRAFT_WIDTH: f32 = 120.;
const HOME_LIFT: f32 = 6.;
const DOCK_TOP: f32 = 8.;
const OVERLAY_INSET: f32 = 80.;
pub const HOME_INSET: f32 = DOCK_TOP + FIELD_HEIGHT + FLOATING_BOTTOM + HOME_LIFT;
const RIGHT_PANEL_MIN_WIDTH: f32 = 320.;
const REVEAL: Duration = Duration::from_millis(70);

fn shadow(y: f32, blur: f32, alpha: f32) -> BoxShadow {
    BoxShadow {
        color: gpui::black().opacity(alpha),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    }
}

pub(super) fn chat_theme(window: &Window) -> Theme {
    let mut colors = theme(window);
    colors.muted_foreground = rgb(if is_dark(window) { 0xb9ae9e } else { 0x6d6459 }).into();
    colors
}

pub(super) fn surface(window: &Window) -> Background {
    if is_dark(window) {
        gradient(0x1e1b17, 0x272117)
    } else {
        gradient(0xfffef9, 0xfff8e3)
    }
}

fn raised_field(dark: bool) -> (Div, Vec<BoxShadow>) {
    let (fill, edge, highlight) = if dark {
        (gradient(0x3b3632, 0x322d29), rgb(0x746858), 0.08)
    } else {
        (gradient(0xffffff, 0xfff6d6), rgb(0xd97706), 0.9)
    };
    let edge = Hsla::from(edge);
    let (raised, sunk) = relief(edge, gpui::white().opacity(highlight), dark);
    let field = div()
        .min_h(px(FIELD_HEIGHT))
        .rounded(radius::LG)
        .pl_4()
        .border_1()
        .border_color(edge.opacity(if dark { 0.5 } else { 0.3 }))
        .bg(fill)
        .shadow(raised);
    (field, sunk)
}

fn gradient(top: u32, bottom: u32) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(rgb(top), 0.),
        linear_color_stop(rgb(bottom), 1.),
    )
}

fn relief(edge: Hsla, highlight: Hsla, dark: bool) -> (Vec<BoxShadow>, Vec<BoxShadow>) {
    let inset = |y: f32, color: Hsla| BoxShadow {
        color,
        offset: point(px(0.), px(y)),
        blur_radius: px(0.),
        spread_radius: px(0.),
        inset: true,
    };
    let raised = vec![
        inset(1., highlight),
        inset(-1., edge.opacity(0.2)),
        BoxShadow {
            color: edge.opacity(if dark { 0.5 } else { 0.25 }),
            offset: point(px(0.), px(1.)),
            blur_radius: px(1.),
            spread_radius: px(0.),
            inset: false,
        },
        shadow(6., 20., if dark { 0.32 } else { 0.1 }),
    ];
    let sunk = vec![
        inset(1., edge.opacity(0.25)),
        shadow(1., 2., if dark { 0.3 } else { 0.08 }),
    ];
    (raised, sunk)
}

pub struct LiveDock {
    pub listening: SharedString,
    pub amplitude: f32,
    pub hovered: bool,
}

pub fn dock_button(
    id: &'static str,
    label: crate::i18n::LocalizedText,
    listening: Option<LiveDock>,
    enabled: bool,
    on_mic: Option<&str>,
    shortcut: Option<String>,
    window: &Window,
    cx: &App,
) -> Stateful<Div> {
    let dark = is_dark(window);
    let live = listening.is_some();
    let (rest, hover, pressed, edge, text) = match (live, dark) {
        (false, false) => (
            gradient(0xfff3c6, 0xfcda86),
            gradient(0xfff6cd, 0xffe196),
            gradient(0xf9d783, 0xfce39f),
            rgb(0xb45309),
            Theme::light().foreground,
        ),
        (false, true) => (
            gradient(0xddb365, 0xc4934a),
            gradient(0xe5bf76, 0xcd9d55),
            gradient(0xbc8b42, 0xd0a358),
            rgb(0x5c4012),
            Theme::light().foreground,
        ),
        (true, false) => (
            gradient(0xfffafa, 0xfeecec),
            gradient(0xfff5f5, 0xfee4e4),
            gradient(0xfddede, 0xfee9e9),
            rgb(0xdc2626),
            rgb(0xc81e1e).into(),
        ),
        (true, true) => (
            gradient(0x33201e, 0x2b1a18),
            gradient(0x3b2422, 0x321d1b),
            gradient(0x291816, 0x311e1c),
            rgb(0x991b1b),
            rgb(0xf87171).into(),
        ),
    };
    let edge = Hsla::from(edge);
    let (raised, sunk) = relief(
        edge,
        gpui::white().opacity(match (live, dark) {
            (true, true) => 0.08,
            (true, false) => 0.9,
            (false, true) => 0.35,
            (false, false) => 0.7,
        }),
        dark,
    );
    let content = match listening {
        Some(live) => live_label(live, label.text, text, cx),
        None => div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                div()
                    .relative()
                    .size(px(16.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("chat/Mic01Icon.svg", 16., text))
                    .when(on_mic.is_some(), |glyph| glyph.child(level(text, cx))),
            )
            .child(div().min_w_0().truncate().child(label.text)),
    };
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .a11y_button(label.text)
        .a11y_disabled_language(!enabled, label.locale)
        .flex_shrink_0()
        .min_h(px(FIELD_HEIGHT))
        .pl(px(14.))
        .pr_4()
        .rounded(radius::LG)
        .border_1()
        .border_color(edge.opacity(if dark { 0.6 } else { 0.35 }))
        .bg(rest)
        .shadow(raised)
        .flex()
        .items_center()
        .text_sm()
        .line_height(px(20.))
        .font_weight(crate::ui::theme::MEDIUM)
        .text_color(text)
        .map(|button| {
            if enabled {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .active(move |style| style.bg(pressed).shadow(sunk))
            } else {
                button.opacity(0.5)
            }
        })
        .child(content)
        .when_some(shortcut.clone(), |button, keys| {
            button.aria_keyshortcuts(keys)
        })
        .when_some(
            match (on_mic, shortcut) {
                (Some(app), keys) => Some(
                    [
                        Some(crate::i18n::tf(
                            "{0} is using the mic. Click to start recording.",
                            &[("0", app)],
                            cx,
                        )),
                        keys,
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" "),
                ),
                (None, keys) => keys,
            },
            |button, hint| button.tooltip(crate::ui::components::tooltip(hint)),
        )
}

fn live_label(live: LiveDock, stop: &'static str, color: Hsla, cx: &App) -> Div {
    let row = |shown: bool| {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .justify_center()
            .gap_2()
            .overflow_hidden()
            .h(px(if shown { 20. } else { 0. }))
    };
    let bars = if cx.reduce_motion() {
        icon("chat/Mic01Icon.svg", 16., color).into_any_element()
    } else {
        dancing_bars("dock-listening", live.amplitude, color).into_any_element()
    };
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(
            row(!live.hovered)
                .when(!live.hovered, |row| {
                    row.debug_selector(|| "dock-listening".into())
                })
                .child(bars)
                .child(div().min_w_0().truncate().child(live.listening)),
        )
        .child(
            row(live.hovered)
                .when(live.hovered, |row| {
                    row.debug_selector(|| "dock-stop".into())
                })
                .child(div().flex_none().size(px(10.)).rounded(px(2.)).bg(color))
                .child(div().min_w_0().truncate().child(stop)),
        )
}

fn level(color: Hsla, cx: &App) -> AnyElement {
    const FOOT: f32 = 6.83;
    const LOW: f32 = 1.5;
    const HIGH: f32 = 6.33;
    let fill = div()
        .absolute()
        .left_0()
        .bottom_0()
        .w(px(16.))
        .overflow_hidden()
        .child(
            svg()
                .path("chat/MicLevelIcon.svg")
                .absolute()
                .left_0()
                .bottom_0()
                .size(px(16.))
                .text_color(color),
        );
    if cx.reduce_motion() {
        return fill
            .h(px(FOOT + LOW + (HIGH - LOW) * 0.6))
            .into_any_element();
    }
    fill.with_animation(
        "dock-mic-level",
        Animation::new(Duration::from_millis(1600)).repeat(),
        |fill, delta| {
            let swell = 0.5 - 0.5 * (std::f32::consts::TAU * delta).cos();
            let flutter = (3. * std::f32::consts::PI * delta).sin().powi(2);
            fill.h(px(FOOT
                + LOW
                + (HIGH - LOW) * (0.6 * swell + 0.4 * flutter)))
        },
    )
    .into_any_element()
}

pub(super) fn icon(path: &'static str, size: f32, color: Hsla) -> Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_none()
        .text_color(color)
}

pub(super) fn spinner(id: impl Into<gpui::ElementId>, size: f32, color: Hsla) -> impl IntoElement {
    icon("chat/LoaderCircleIcon.svg", size, color).with_animation(
        id,
        Animation::new(Duration::from_secs(1)).repeat(),
        |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
    )
}

pub fn reserved_width(chat: &Entity<ChatView>, window: &Window, cx: &App) -> f32 {
    chat.read(cx).docked_width(window)
}

struct ResizeChat;

pub fn right_panel(chat: &Entity<ChatView>, window: &Window, cx: &App) -> Option<AnyElement> {
    let width = reserved_width(chat, window, cx);
    if width == 0. {
        return None;
    }
    let colors = theme(window);
    let resize = chat.clone();
    Some(
        div()
            .id("chat-right-panel")
            .debug_selector(|| "chat-right-panel".into())
            .relative()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(surface(window))
            .border_l_1()
            .when(!cfg!(target_os = "macos"), |panel| panel.border_r_1())
            .border_color(colors.border)
            .overflow_hidden()
            .on_drag_move(move |event: &gpui::DragMoveEvent<ResizeChat>, window, cx| {
                let total = f32::from(window.viewport_size().width);
                if total > 0. {
                    let fraction = (total - f32::from(event.event.position.x)) / total;
                    resize.update(cx, |chat, cx| {
                        chat.right_fraction = fraction.clamp(0.2, 0.5);
                        cx.notify();
                    });
                }
            })
            .child(chat.clone())
            .child(
                div()
                    .id("chat-right-panel-resize")
                    .absolute()
                    .left_0()
                    .top_0()
                    .w(px(4.))
                    .h_full()
                    .cursor_col_resize()
                    .on_drag(ResizeChat, |_, _, _, cx| cx.new(|_| gpui::Empty)),
            )
            .into_any_element(),
    )
}

fn cta_column() -> Div {
    div()
        .w_full()
        .max_w(px(CTA_MAX_WIDTH + 2. * CTA_MARGIN))
        .px(px(CTA_MARGIN))
}

fn at_rest(away: f32) -> Div {
    div()
        .absolute()
        .top(px(-OVERLAY_INSET * away))
        .left_0()
        .size_full()
}

pub fn note_width(content: impl IntoElement, full_width: bool) -> AnyElement {
    if full_width {
        return content.into_any_element();
    }
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .justify_center()
        .child(
            cta_column()
                .min_w_0()
                .px(px(CTA_MARGIN - NOTE_INSET))
                .child(content),
        )
        .into_any_element()
}

pub fn overlay_inset(
    chat: &Entity<ChatView>,
    overlay: &Option<AnyElement>,
    window: &Window,
    cx: &App,
) -> Pixels {
    if overlay.is_some() && reserved_width(chat, window, cx) == 0. {
        px(OVERLAY_INSET)
    } else {
        px(0.)
    }
}

fn backdrop() -> impl IntoElement {
    canvas(
        |bounds, window, cx| {
            let gap = crate::application::toasts::take_clickable_behind_chat(window, cx)
                .map(|gap| gap.intersect(&bounds))
                .filter(|gap| !gap.is_empty());
            let sides = match gap {
                Some(gap) => vec![
                    Bounds::from_corners(bounds.origin, point(bounds.right(), gap.top())),
                    Bounds::from_corners(gap.top_right(), point(bounds.right(), gap.bottom())),
                    Bounds::from_corners(point(bounds.left(), gap.top()), gap.bottom_left()),
                    Bounds::from_corners(point(bounds.left(), gap.bottom()), bounds.bottom_right()),
                ],
                None => vec![bounds],
            };
            for side in sides {
                window.insert_hitbox(side, HitboxBehavior::BlockMouse);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

fn shown_mode(chat: &Entity<ChatView>, window: &Window, cx: &App) -> ChatMode {
    match chat.read(cx).mode {
        ChatMode::RightPanelOpen if reserved_width(chat, window, cx) == 0. => {
            ChatMode::FloatingOpen
        }
        mode => mode,
    }
}

pub fn dock_shown(chat: &Entity<ChatView>, window: &Window, cx: &App) -> bool {
    shown_mode(chat, window, cx) != ChatMode::FloatingOpen
}

pub fn overlay(
    chat: &Entity<ChatView>,
    route: &Route,
    button: Option<Stateful<Div>>,
    popover: Option<AnyElement>,
    shortcut: Option<String>,
    window: &Window,
    cx: &App,
) -> Option<AnyElement> {
    let colors = if is_dark(window) {
        chat_theme(window)
    } else {
        theme(window)
    };
    let mode = shown_mode(chat, window, cx);
    let on_home = matches!(route, Route::Home);
    let lift = if on_home { px(HOME_LIFT) } else { px(0.) };
    match mode {
        ChatMode::FloatingClosed | ChatMode::RightPanelOpen
            if state::shows_cta(route)
                && (mode == ChatMode::FloatingClosed || button.is_some()) =>
        {
            let open = chat.clone();
            let dark = is_dark(window);
            let (field, sunk) = raised_field(dark);
            let (hover, pressed) = if dark {
                (gradient(0x423c37, 0x38332e), gradient(0x312c28, 0x39342f))
            } else {
                (gradient(0xffffff, 0xfffae6), gradient(0xfff6d6, 0xfffbeb))
            };
            let with_field = mode == ChatMode::FloatingClosed;
            let with_button = button.is_some();
            let button = button.map(|button| {
                if with_field {
                    button.rounded_l(radius::FULL)
                } else {
                    button
                        .max_w_full()
                        .rounded(radius::FULL)
                        .child(crate::application::toasts::keep_clear())
                }
            });
            let slides = with_field && matches!(route, Route::Session(_));
            let away = if slides {
                chat.read(cx).dock_away(cx)
            } else {
                0.
            };
            let button = button.map(|button| {
                button.when(with_field, |button| {
                    button.child(at_rest(away).child(crate::application::toasts::keep_clear()))
                })
            });
            if slides && chat.read(cx).is_dock_moving(cx) {
                window.request_animation_frame();
            }
            let near = chat.clone();
            let press = chat.clone();
            let cta = if matches!(route, Route::Task(_)) {
                crate::i18n::t_resolved("Work on this task", cx)
            } else {
                crate::i18n::t_resolved("Ask anything", cx)
            };
            Some(
                div()
                    .when(with_field || on_home, |dock| dock.absolute().inset_0())
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .items_center()
                    .child(
                        cta_column()
                            .relative()
                            .top(px(OVERLAY_INSET * away))
                            .pt(px(DOCK_TOP))
                            .pb(px(FLOATING_BOTTOM) + lift)
                            .flex()
                            .gap_1()
                            .when(!with_field, |bar| bar.justify_center())
                            .when(with_field || on_home, |bar| bar.block_mouse_except_scroll())
                            .children(popover.map(|popover| {
                                deferred(
                                    div()
                                        .absolute()
                                        .left(px(CTA_MARGIN))
                                        .right(px(CTA_MARGIN))
                                        .bottom(
                                            px(FLOATING_BOTTOM + FIELD_HEIGHT + DOCK_TOP) + lift,
                                        )
                                        .flex()
                                        .when(!with_field, |row| row.justify_center())
                                        .child(popover),
                                )
                            }))
                            .children(button)
                            .when(with_field, |bar| {
                                bar.child(
                                    field
                                        .rounded_r(radius::FULL)
                                        .when(!with_button, |field| field.rounded_l(radius::FULL))
                                        .id("chat-cta")
                                        .debug_selector(|| "chat-cta".into())
                                        .a11y_button(cta.text)
                                        .a11y_language(cta.locale)
                                        .when_some(shortcut.clone(), |field, keys| {
                                            field.aria_keyshortcuts(keys)
                                        })
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .pr_4()
                                        .hover(move |style| style.bg(hover))
                                        .active(move |style| style.bg(pressed).shadow(sunk))
                                        .cursor_text()
                                        .text_sm()
                                        .line_height(px(20.))
                                        .text_color(colors.muted_foreground)
                                        .on_click(move |_, window, cx| {
                                            open.update(cx, |chat, cx| {
                                                chat.event(ChatEvent::Open, window, cx)
                                            })
                                        })
                                        .on_a11y_action(
                                            gpui::AccessibleAction::Click,
                                            move |_, window, cx| {
                                                if !crate::ui::a11y::is_window_input_blocked(
                                                    window, cx,
                                                ) {
                                                    press.update(cx, |chat, cx| {
                                                        chat.event(ChatEvent::Open, window, cx)
                                                    });
                                                }
                                            },
                                        )
                                        .child(
                                            at_rest(away).child(
                                                crate::application::toasts::keep_field_clear(),
                                            ),
                                        )
                                        .child(div().flex_1().min_w_0().truncate().child(cta.text))
                                        .children(
                                            shortcut
                                                .map(|keys| div().flex_none().pl_2().child(keys)),
                                        ),
                                )
                            }),
                    )
                    .when(slides, |dock| {
                        dock.child(
                            div()
                                .id("dock-pointer")
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(px(OVERLAY_INSET))
                                .on_mouse_move(move |_, _, cx| {
                                    near.update(cx, |chat, cx| chat.pointer_near_dock(cx))
                                }),
                        )
                    })
                    .into_any_element(),
            )
        }
        ChatMode::FloatingOpen => {
            let close = chat.clone();
            let state = chat.read(cx);
            let dark = is_dark(window);
            let measured = state.panel_bounds.clone();
            let height = f32::from(measured.get().size.height);
            let reveal = state
                .revealed_at
                .filter(|at| height > 0. && at.elapsed() < REVEAL)
                .map(|_| state.reveals);
            let panel = div()
                .id("chat-floating-panel")
                .occlude()
                .w_full()
                .max_w(px(FLOATING_MAX_WIDTH))
                .when(reveal.is_none(), |view| view.max_h_full())
                .when(reveal.is_some(), |view| view.h(px(height)).flex_shrink_0())
                .flex()
                .flex_col()
                .min_h_0()
                .overflow_hidden()
                .rounded_t(radius::FLOATING)
                .rounded_b(px(PANEL_BOTTOM_RADIUS))
                .border_1()
                .border_color(if dark {
                    rgba(0xffcf7638)
                } else {
                    rgba(0xb4530933)
                })
                .bg(surface(window))
                .shadow(vec![shadow(
                    if dark { 16. } else { 12. },
                    if dark { 40. } else { 32. },
                    if dark { 0.4 } else { 0.14 },
                )])
                .child(chat.clone())
                .child(
                    canvas(|_, _, _| (), move |bounds, (), _, _| measured.set(bounds))
                        .absolute()
                        .inset_0(),
                );
            let panel = match reveal {
                Some(generation) => {
                    const START: f32 = FIELD_HEIGHT + PANEL_INSET;
                    div()
                        .w_full()
                        .max_w(px(FLOATING_MAX_WIDTH))
                        .flex()
                        .flex_col()
                        .justify_end()
                        .overflow_hidden()
                        .child(panel)
                        .with_animation(
                            ("chat-reveal", generation),
                            Animation::new(REVEAL),
                            move |view, delta| view.h(px(START + (height - START) * delta)),
                        )
                        .into_any_element()
                }
                None => panel.into_any_element(),
            };
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .child(backdrop())
                    .child(
                        div()
                            .id("chat-floating-frame")
                            .size_full()
                            .flex()
                            .flex_col()
                            .justify_end()
                            .items_center()
                            .px(px(CTA_MARGIN - PANEL_INSET))
                            .pt(px(46.))
                            .pb(px(FLOATING_BOTTOM - PANEL_INSET) + lift)
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                close.update(cx, |chat, cx| {
                                    if chat.draft_empty(cx) {
                                        chat.event(ChatEvent::Close, window, cx);
                                    }
                                })
                            })
                            .child(panel),
                    )
                    .into_any_element(),
            )
        }
        _ => None,
    }
}

fn context_length_error(message: &str) -> bool {
    let message = message.to_lowercase();
    (message.contains("n_keep") && message.contains("n_ctx"))
        || (message.contains("context") && message.contains("exceeds"))
        || message.contains("context length")
        || message.contains("context size")
}

fn history_rotations(progress: f32) -> (Transformation, Transformation) {
    let rewind = if progress == 1. { 0. } else { -TAU * progress };
    (
        Transformation::rotate(gpui::radians(rewind)),
        Transformation::rotate(gpui::radians(PI * progress)),
    )
}

impl ChatView {
    pub(super) fn docked_width(&self, window: &Window) -> f32 {
        if self.mode != ChatMode::RightPanelOpen {
            return 0.;
        }
        let total = f32::from(window.viewport_size().width);
        let width = (total * self.right_fraction).max(RIGHT_PANEL_MIN_WIDTH);
        let session = matches!(self.route, Route::Session(_));
        let home = self.route == Route::Home;
        if !session && !home && self.sidebar_width == 0. {
            return width;
        }
        let page = if self.note.is_some() {
            crate::note_window::NOTE_MIN_WIDTH
        } else {
            crate::workspace::navigation::NOTE_SURFACE_MIN_WIDTH
        };
        let (sidebar, shown) = if session || home || self.route.custom_sidebar() {
            (self.sidebar_width, self.sidebar_shown)
        } else {
            (0., 0.)
        };
        if total < page + sidebar + RIGHT_PANEL_MIN_WIDTH {
            return 0.;
        }
        width.min(total - page - shown)
    }

    fn toolbar_button(
        &self,
        id: &'static str,
        path: &'static str,
        size: f32,
        colors: &Theme,
        listener: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let label = crate::i18n::t_resolved(
            match id {
                "chat-new" => "New chat",
                "chat-close" => "Close chat",
                _ => "Open in right panel",
            },
            cx,
        );
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .tooltip(crate::ui::components::tooltip(label.text))
            .group(id)
            .size(px(size))
            .rounded(radius::FULL)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(colors.muted.opacity(0.8)))
            .active(|style| style.bg(colors.muted))
            .on_click(cx.listener(move |this, _, window, cx| listener(this, window, cx)))
            .child(
                icon(path, 16., colors.muted_foreground)
                    .group_hover(id, |style| style.text_color(colors.foreground)),
            )
    }

    fn toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let colors = chat_theme(window);
        let right = self.mode == ChatMode::RightPanelOpen;
        let button = if right { 28. } else { 32. };
        let actions = div()
            .flex()
            .flex_none()
            .items_center()
            .when(!self.entries.is_empty(), |actions| {
                actions.child(self.toolbar_button(
                    "chat-new",
                    "chat/PlusIcon.svg",
                    button,
                    &colors,
                    |this, _, cx| this.new_chat(cx),
                    cx,
                ))
            })
            .child(self.toolbar_button(
                if right { "chat-close" } else { "chat-right" },
                "workspace/SidebarRightIcon.svg",
                button,
                &colors,
                move |this, window, cx| {
                    let event = if right {
                        ChatEvent::Close
                    } else {
                        ChatEvent::OpenRightPanel
                    };
                    this.event(event, window, cx);
                },
                cx,
            ));
        let note_bar =
            right && matches!(self.route, Route::Session(_)) && self.docked_width(window) > 0.;
        div()
            .flex()
            .flex_shrink_0()
            .when(note_bar, |view| {
                view.items_center().h(crate::zoom::title_bar_height(cx))
            })
            .when(right && !note_bar, |view| {
                view.h(px(36.)).items_start().pt(px(9.)).children(
                    crate::platform::windows::title_bar_space()
                        .map(|space| space.absolute().top_0().left(px(4.)).right_0().h(px(9.))),
                )
            })
            .when(!right, |view| view.h(px(44.)).items_center())
            .child(
                div()
                    .flex()
                    .size_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .when(right, |view| view.pl_3().pr_1())
                    .when(!right, |view| view.px_3())
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .child(self.history_button(button, window, cx))
                            .when(right, |view| {
                                view.h_full()
                                    .children(crate::platform::windows::title_bar_space())
                            }),
                    )
                    .child(actions),
            )
    }

    const HISTORY_ROW: f32 = 50.;
    const HISTORY_GAP: f32 = 2.;
    const HISTORY_COMPACT_WIDTH: f32 = 180.;

    fn history_button(&self, button: f32, window: &Window, cx: &mut Context<Self>) -> Div {
        const PILL: f32 = 60.;
        let colors = chat_theme(window);
        let open = self.history_open;
        let progress = self.history_progress(cx);
        let (clock, chevron) = history_rotations(progress);
        if (open && progress < 1.) || (!open && progress > 0.) {
            window.request_animation_frame();
        }
        let expanded = open || progress > 0.;
        let actions = if self.entries.is_empty() { 1. } else { 2. };
        let docked = self.docked_width(window);
        let available_width = if docked > 0. {
            docked - actions * button - 16.
        } else {
            let width = f32::from(self.panel_bounds.get().size.width);
            let beside_actions = width - actions * button - 24.;
            if beside_actions >= Self::HISTORY_COMPACT_WIDTH {
                beside_actions
            } else {
                width - 2. * PANEL_INSET
            }
        };
        let width = available_width.clamp(PILL, 288.);
        let rows = if self.groups.is_empty() {
            2.
        } else {
            self.groups.len().min(4) as f32
        };
        let list_height = rows * Self::HISTORY_ROW
            + (rows - 1.) * Self::HISTORY_GAP
            + f32::from(floating::MENU_PADDING);
        let messages_height = f32::from(self.scroll.handle().bounds().size.height);
        let body = list_height.min(messages_height.max(Self::HISTORY_ROW));
        let fade = ((progress - 0.35) / 0.65).clamp(0., 1.);
        let label = crate::i18n::t_resolved("Chat history", cx);
        let header = div()
            .id("chat-history")
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .aria_expanded(open)
            .w(px(PILL - 2.))
            .h(px(button - 2.))
            .pl(px(11.))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                if !this.focus.contains_focused(window, cx) {
                    this.focus.focus(window, cx);
                }
                this.toggle_history(cx);
            }))
            .child(
                icon("chat/HistoryIcon.svg", 16., colors.muted_foreground)
                    .with_transformation(clock),
            )
            .child(
                icon("ArrowDown01Icon.svg", 14., colors.muted_foreground)
                    .with_transformation(chevron),
            );
        let slot = div()
            .relative()
            .flex_none()
            .ml(px(-8.))
            .w(px(PILL))
            .h(px(button));
        let panel = div()
            .id("chat-history-surface")
            .w(px(PILL + (width - PILL) * progress))
            .h(px(button + body * progress))
            .rounded(px(button / 2.) + (radius::FLOATING - px(button / 2.)) * progress)
            .overflow_hidden()
            .border_1()
            .border_color(colors.app_floating_border.opacity(progress))
            .child(header);
        if !expanded {
            return slot.child(panel.hover(|style| style.bg(colors.muted.opacity(0.8))));
        }
        let panel = panel
            .occlude()
            .bg(colors.app_floating_panel.opacity(progress))
            .shadow(vec![shadow(6., 16., 0.16 * progress)])
            .when(open, |panel| {
                panel.on_mouse_down_out(cx.listener(
                    |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.set_history_open(false, cx);
                        if this.mode != ChatMode::FloatingClosed
                            && this.docked_width(window) == 0.
                            && !this.panel_bounds.get().contains(&event.position)
                        {
                            cx.stop_propagation();
                        }
                    },
                ))
            })
            .child(
                self.history_menu(width, &colors, cx)
                    .w(px(width - 2.))
                    .h(px(body))
                    .opacity(fade),
            );
        slot.child(div().absolute().top_0().left_0().child(deferred(panel)))
    }

    fn history_menu(&self, width: f32, colors: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let now = Utc::now();
        let items = self.groups.iter().map(|group| {
            let active = self.group.as_ref() == Some(&group.id);
            let id = group.id.clone();
            div()
                .id(SharedString::from(format!("chat-group-{}", group.id)))
                .a11y_menu_check(group.title.to_string(), active)
                .w_full()
                .h(px(Self::HISTORY_ROW))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .rounded(radius::nested(
                    radius::FLOATING,
                    floating::BORDER + floating::MENU_PADDING,
                ))
                .cursor_pointer()
                .when(active, |view| {
                    view.bg(colors.muted).hover(|s| s.bg(colors.accent))
                })
                .when(!active, |view| {
                    view.hover(|s| s.bg(colors.accent))
                        .active(|s| s.bg(colors.muted))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.history_open {
                        this.select_group(id.clone(), cx);
                    }
                }))
                .when(width >= Self::HISTORY_COMPACT_WIDTH, |row| {
                    row.child(icon(
                        "chat/MessageCircleIcon.svg",
                        14.,
                        colors.muted_foreground,
                    ))
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .line_height(px(20.))
                                .font_weight(crate::ui::theme::MEDIUM)
                                .text_color(if active {
                                    colors.foreground
                                } else {
                                    colors.muted_foreground
                                })
                                .child(SharedString::from(group.title.clone())),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .truncate()
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(
                                    group
                                        .created_at
                                        .map(|at| state::distance_to_now(at, now))
                                        .unwrap_or_default(),
                                ),
                        ),
                )
        });
        div()
            .id("chat-history-menu")
            .a11y_group(gpui::Role::Menu, "Recent chats")
            .overflow_y_scroll()
            .px(floating::MENU_PADDING)
            .pb(floating::MENU_PADDING)
            .when(self.groups.is_empty(), |view| {
                view.child(
                    div()
                        .px_3()
                        .h(px(2. * Self::HISTORY_ROW + Self::HISTORY_GAP))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .child(
                            icon(
                                "chat/MessageCircleIcon.svg",
                                24.,
                                colors.muted_foreground.opacity(0.7),
                            )
                            .mb(px(6.)),
                        )
                        .child({
                            let empty_label = crate::i18n::t_resolved("No recent chats", cx);
                            div()
                                .id("chat-history-empty")
                                .a11y_text(empty_label.text)
                                .a11y_language(empty_label.locale)
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(empty_label.text)
                        }),
                )
            })
            .when(!self.groups.is_empty(), |view| {
                view.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Self::HISTORY_GAP))
                        .children(items),
                )
            })
    }

    fn timestamp(
        &self,
        at: Option<chrono::DateTime<Utc>>,
        with_day: bool,
        colors: &Theme,
        cx: &App,
    ) -> Option<Div> {
        let locale = crate::i18n::current_locale(cx);
        at.map(|at| {
            div()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(state::local_timestamp_for_locale(at, with_day, locale))
        })
    }

    fn visible_parts(
        &self,
        entry: &Entry,
        style: &markdown::Style,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut segment = 0;
        let mut parts = Vec::new();
        let mut receipts = Vec::new();
        for part in &entry.message.parts {
            match part {
                Display::Text(_) => {
                    if let Some(blocks) = entry.blocks.get(segment) {
                        let key = if segment == 0 {
                            format!("chat-md-{}", entry.message.id)
                        } else {
                            format!("chat-md-{}-{segment}", entry.message.id)
                        };
                        parts.push(markdown::render(blocks, style, &key));
                    }
                    segment += 1;
                }
                Display::Tool(tool) if tool.edit() && !entry.message.user => {
                    let card = self.edit_card(tool, style, colors, window, cx);
                    if self.shows_receipt(tool, cx) {
                        receipts.push(card);
                    } else {
                        parts.push(card);
                    }
                }
                _ => {}
            }
        }
        parts.extend(receipts);
        parts
    }

    fn message(
        &self,
        entry: &Entry,
        last_assistant: bool,
        style: &markdown::Style,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let message = &entry.message;
        let user = message.user;
        let group = SharedString::from(format!("chat-message-{}", message.id));
        let copied = self.copied.as_deref() == Some(message.id.as_str());
        let (id, text) = (message.id.clone(), message.text());
        let body = self.visible_parts(entry, style, colors, window, cx);
        let speaker_label = if user {
            crate::i18n::t_resolved("You", cx)
        } else {
            crate::i18n::LocalizedText::english("Anarlog AI")
        };
        let copy_message_label = crate::i18n::t_resolved("Copy message", cx);
        let regenerate_message_label = crate::i18n::t_resolved("Regenerate message", cx);
        div()
            .id(SharedString::from(format!("chat-message-{}", message.id)))
            .role(gpui::Role::ListItem)
            .aria_label(speaker_label.text)
            .a11y_language(speaker_label.locale)
            .aria_description(text.clone())
            .flex()
            .py_2()
            .when(user, |view| view.justify_end())
            .child(
                div()
                    .group(group.clone())
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .when(user, |view| view.max_w(gpui::relative(0.85)).items_end())
                    .when(!user, |view| view.w_full())
                    .child(
                        div()
                            .min_w_0()
                            .max_w_full()
                            .text_sm()
                            .line_height(px(20.))
                            .when(user, |view| {
                                view.bg(rgb(if is_dark(window) { 0x49391f } else { 0xffedbb }))
                                    .rounded(px(SINGLE_LINE_BUBBLE_MAX_HEIGHT / 2.))
                                    .px_3()
                                    .py_1()
                                    .text_color(colors.foreground)
                            })
                            .when(!user, |view| view.w_full().text_color(colors.foreground))
                            .when(!user, |view| {
                                view.children(self.activity(
                                    &message.id,
                                    &message.parts,
                                    false,
                                    colors,
                                    window,
                                    cx,
                                ))
                            })
                            .children(body),
                    )
                    .child(
                        div()
                            .mt_1()
                            .min_h(px(24.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .opacity(0.)
                            .group_hover(group, |style| style.opacity(1.))
                            .when(!user, |view| {
                                view.child(
                                    div()
                                        .id(SharedString::from(format!("chat-copy-{}", message.id)))
                                        .a11y_button(copy_message_label.text)
                                        .a11y_language(copy_message_label.locale)
                                        .p_1()
                                        .rounded(radius::FULL)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy(id.clone(), text.clone(), cx)
                                        }))
                                        .child(if copied {
                                            icon("chat/CheckIcon.svg", 14., rgb(0x22c55e).into())
                                        } else {
                                            icon("chat/CopyIcon.svg", 14., colors.muted_foreground)
                                        }),
                                )
                                .when(last_assistant, |view| {
                                    view.child(
                                        div()
                                            .id("chat-regenerate")
                                            .a11y_button(regenerate_message_label.text)
                                            .a11y_language(regenerate_message_label.locale)
                                            .p_1()
                                            .rounded(radius::FULL)
                                            .cursor_pointer()
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.regenerate(cx)),
                                            )
                                            .child(icon(
                                                "chat/RotateCcwIcon.svg",
                                                14.,
                                                colors.muted_foreground,
                                            )),
                                    )
                                })
                            })
                            .children(self.timestamp(message.created_at, false, colors, cx)),
                    ),
            )
            .into_any_element()
    }

    fn empty_state(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let colors = chat_theme(window);
        match self.model_ready(cx)? {
            false => Some(
                div()
                    .flex()
                    .flex_col()
                    .py_2()
                    .pb_1()
                    .child(
                        div()
                            .mb_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("chat-setup-title")
                                    .a11y_heading("Anarlog AI", 2)
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font(crate::ui::theme::heading_font())
                                    .text_color(colors.foreground)
                                    .child("Anarlog AI"),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(rgb(0xbae6fd))
                                    .bg(rgb(0xe0f2fe))
                                    .text_color(rgb(0x0c4a6e))
                                    .text_size(px(10.))
                                    .line_height(px(15.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(crate::i18n::t("Beta", cx)),
                            ),
                    )
                    .child({
                        let description = crate::i18n::t_resolved(
                            "Hi, I'm Anarlog AI. Set up a language model and I'll be ready to help.",
                            cx,
                        );
                        div()
                            .id("chat-setup-description")
                            .a11y_text(description.text)
                            .a11y_language(description.locale)
                            .mb_2()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(description.text)
                    })
                    .child({
                        let open_settings = crate::i18n::t_resolved("Open AI Settings", cx);
                        div()
                            .id("chat-open-ai-settings")
                            .a11y_button(open_settings.text)
                            .a11y_language(open_settings.locale)
                            .flex()
                            .flex_none()
                            .self_start()
                            .items_center()
                            .gap(px(6.))
                            .px_3()
                            .py(px(6.))
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(colors.primary)
                            .bg(colors.primary)
                            .text_color(colors.primary_foreground)
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .shadow(vec![BoxShadow {
                                color: rgba(0x57534e2e).into(),
                                offset: point(px(0.), px(4.)),
                                blur_radius: px(14.),
                                spread_radius: px(0.),
                                inset: false,
                            }])
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.primary.opacity(0.9)))
                            .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx)))
                            .child(icon("chat/SparkleIcon.svg", 12., colors.primary_foreground))
                            .child(open_settings.text)
                    })
                    .into_any_element(),
            ),
            true => {
                let context = self.context.is_some()
                    || !self.dropped.is_empty()
                    || !self.composer.read(cx).context_refs().is_empty();
                let suggestions: Vec<(&'static str, &'static str, &'static str, bool)> = if self
                    .live_meeting(cx)
                {
                    vec![
                        (
                            "Recap the last 5 minutes.",
                            "chat/HistoryIcon.svg",
                            "Recap what was discussed in the last 5 minutes of this meeting. Use the transcript timestamps, where the latest one is now.",
                            false,
                        ),
                        (
                            "Suggest what to ask next.",
                            "chat/LightbulbIcon.svg",
                            "Based on the conversation so far, suggest a few questions I could ask next.",
                            false,
                        ),
                        (
                            "List action items so far.",
                            "chat/ListChecksIcon.svg",
                            "What action items have come up so far in this meeting?",
                            false,
                        ),
                    ]
                } else {
                    let mut suggestions = Vec::new();
                    if self.summary_shown(cx) {
                        suggestions.extend([
                            (
                                "Make the summary shorter.",
                                "chat/ArrowShrinkIcon.svg",
                                "Make the current summary noticeably shorter than it is now. Keep every decision, owner, deadline, and open question; cut repetition and secondary detail.",
                                true,
                            ),
                            (
                                "Make the summary longer.",
                                "chat/ArrowExpandIcon.svg",
                                "Make the current summary more detailed than it is now. Add supporting context, rationale, and examples from the transcript without inventing anything.",
                                true,
                            ),
                        ]);
                    }
                    suggestions.extend([
                        (
                            "List action items.",
                            "chat/ListChecksIcon.svg",
                            if context {
                                "What are my action items from this meeting?"
                            } else {
                                "What are my outstanding action items across my meetings?"
                            },
                            false,
                        ),
                        (
                            "Draft follow-up email.",
                            "chat/Mail01Icon.svg",
                            if context {
                                "Draft a follow-up email to the participants"
                            } else {
                                "Draft a follow-up email for my most recent meeting."
                            },
                            false,
                        ),
                        (
                            "Find key decisions.",
                            "Search01Icon.svg",
                            if context {
                                "What were the key decisions that have been made?"
                            } else {
                                "What key decisions were made in my recent meetings?"
                            },
                            false,
                        ),
                    ]);
                    suggestions
                };
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .pb_1()
                        .children(suggestions.into_iter().map(|(label, path, prompt, edits_summary)| {
                            let display_label = crate::i18n::t_resolved(label, cx);
                            let translated_prompt = crate::i18n::t(prompt, cx);
                            div()
                                .id(label)
                                .a11y_button(display_label.text)
                                .a11y_language(display_label.locale)
                                .group(label)
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .py_2()
                                .px_3()
                                .rounded(radius::FULL)
                                .cursor_pointer()
                                .text_sm()
                                .line_height(px(20.))
                                .text_color(colors.muted_foreground)
                                .hover(move |style| {
                                    style.bg(colors.muted.opacity(0.55))
                                        .text_color(colors.foreground)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let refs = this.pending_refs(cx);
                                    let summary = edits_summary
                                        .then(|| this.shown_summary(cx))
                                        .flatten();
                                    this.submit(translated_prompt.to_owned(), refs, summary, cx)
                                }))
                                .child(
                                    div().size(px(24.)).flex().items_center().justify_center().child(
                                        icon(path, 16., colors.muted_foreground.opacity(0.75))
                                            .group_hover(label, |style| {
                                                style.text_color(colors.foreground)
                                            }),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(display_label.text),
                                )
                        }))
                        .into_any_element(),
                )
            }
        }
    }

    fn markdown_colors(mut colors: Theme, window: &Window) -> Theme {
        if is_dark(window) {
            colors.primary = rgb(0xffdf90).into();
        }
        colors
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let colors = chat_theme(window);
        let right = self.mode == ChatMode::RightPanelOpen;
        let style = markdown::Style {
            colors: Self::markdown_colors(colors, window),
            mono: monospace_font(cx),
            chat: cx.weak_entity(),
            menu: self.markdown.menu.clone(),
            copied: self.markdown.copied.clone(),
            selection: Some(self.markdown.selection.render()),
            streaming: false,
            locale: crate::i18n::current_locale(cx),
        };
        let last_assistant = self.entries.iter().rposition(|entry| !entry.message.user);
        let busy = self.busy();
        let streaming = busy
            && !(self.stream_text.trim().is_empty()
                && self.stream_reasoning.trim().is_empty()
                && self.stream_tools.is_empty());
        let mut content = div()
            .flex()
            .flex_col()
            .when(right, |view| {
                view.min_h_full().flex_shrink_0().px_3().py_5()
            })
            .when(!right, |view| view.px_5().py_3())
            .when(right, |view| view.child(div().flex_1()));
        if self.entries.is_empty() && !busy {
            content = content.children(self.empty_state(window, cx));
        } else {
            content = content
                .children(
                    self.entries
                        .first()
                        .and_then(|entry| {
                            self.timestamp(entry.message.created_at, true, &colors, cx)
                        })
                        .map(|stamp| div().pt_2().pb_4().flex().justify_center().child(stamp)),
                )
                .children(self.entries.iter().enumerate().map(|(index, entry)| {
                    self.message(
                        entry,
                        Some(index) == last_assistant && !busy,
                        &style,
                        &colors,
                        window,
                        cx,
                    )
                }));
            if streaming {
                let (receipts, inline_edits): (Vec<_>, Vec<_>) = self
                    .stream_tools
                    .iter()
                    .filter(|tool| tool.edit())
                    .partition(|tool| self.shows_receipt(tool, cx));
                content = content.child(
                    div().flex().py_2().child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.foreground)
                            .children(
                                self.activity(
                                    "streaming",
                                    &std::iter::once(Display::Reasoning(
                                        self.stream_reasoning.clone(),
                                    ))
                                    .chain(self.stream_tools.iter().cloned().map(Display::Tool))
                                    .collect::<Vec<_>>(),
                                    !self
                                        .stream_tools
                                        .iter()
                                        .any(|tool| tool.edit() && tool.running()),
                                    &colors,
                                    window,
                                    cx,
                                ),
                            )
                            .children(
                                inline_edits
                                    .iter()
                                    .map(|tool| self.edit_card(tool, &style, &colors, window, cx))
                                    .collect::<Vec<_>>(),
                            )
                            .child(markdown::render(
                                &self.stream_blocks,
                                &markdown::Style {
                                    streaming: true,
                                    ..style.clone()
                                },
                                "chat-md-stream",
                            ))
                            .children(
                                receipts
                                    .iter()
                                    .map(|tool| self.edit_card(tool, &style, &colors, window, cx))
                                    .collect::<Vec<_>>(),
                            ),
                    ),
                );
            } else if busy {
                let thinking = crate::i18n::t_resolved("Thinking...", cx);
                content = content.child(
                    div().flex().py_2().child(crate::i18n::locale_scope(
                        "chat-thinking-locale",
                        thinking.locale,
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.foreground)
                            .child(spinner("chat-thinking", 16., colors.foreground))
                            .child(thinking.text)
                            .id("chat-thinking-status")
                            .a11y_status(thinking.text, false),
                    )),
                );
            }
            if let Phase::Failed(error) = &self.phase {
                let retry_label = crate::i18n::t_resolved("Retry", cx);
                content = content.child(
                    div().flex().py_2().child(
                        div()
                            .id("chat-error")
                            .a11y_status(error.clone(), true)
                            .group("chat-error")
                            .relative()
                            .max_w_full()
                            .rounded(radius::LG)
                            .border_1()
                            .border_color(rgb(0xfecaca))
                            .bg(rgb(0xfef2f2))
                            .px_3()
                            .py_1()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(rgb(0xb91c1c))
                            .child(SharedString::from(error.clone()))
                            .when(context_length_error(error), |view| {
                                let help_label =
                                    crate::i18n::t_resolved("Learn how to fix this", cx);
                                view.child(
                                    div()
                                        .id("chat-context-length-help")
                                        .a11y_link(help_label.text)
                                        .a11y_language(help_label.locale)
                                        .mt_2()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(rgb(0xb91c1c))
                                        .hover(|style| style.text_color(rgb(0x7f1d1d)))
                                        .underline()
                                        .cursor_pointer()
                                        .on_click(|_, _, cx| {
                                            let base = std::env::var("VITE_WEB_APP_URL")
                                                .unwrap_or_else(|_| "https://anarlog.so".into());
                                            cx.open_url(&format!(
                                                "{}/docs/faq/local-llm-setup#context-length-error",
                                                base.trim_end_matches('/')
                                            ));
                                        })
                                        .child(icon(
                                            "chat/ExternalLinkIcon.svg",
                                            12.,
                                            rgb(0xb91c1c).into(),
                                        ))
                                        .child(help_label.text),
                                )
                            })
                            .child(
                                div()
                                    .id("chat-retry")
                                    .a11y_button(retry_label.text)
                                    .a11y_language(retry_label.locale)
                                    .absolute()
                                    .top(px(-4.))
                                    .right(px(-4.))
                                    .p_1()
                                    .rounded(radius::FULL)
                                    .bg(rgb(0xfee2e2))
                                    .hover(|style| style.bg(rgb(0xfecaca)))
                                    .cursor_pointer()
                                    .opacity(0.)
                                    .group_hover("chat-error", |style| style.opacity(1.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.phase = Phase::Ready;
                                        this.regenerate(cx);
                                    }))
                                    .child(icon(
                                        "chat/RotateCcwIcon.svg",
                                        12.,
                                        rgb(0xdc2626).into(),
                                    )),
                            ),
                    ),
                );
            }
        }
        content = content.child(div().id("chat-scroll-anchor").h(px(1.)).flex_shrink_0());
        self.scroll.sync_render(true);
        let max_height = (f32::from(window.viewport_size().height) * 0.7).min(576.);
        let show_recent =
            !self.entries.is_empty() && !self.scroll.is_pinned() && !self.scroll.is_at_bottom();
        div()
            .id("chat-body")
            .relative()
            .flex()
            .flex_col()
            .min_h_0()
            .when(right, |view| view.flex_1())
            .child(
                div()
                    .id("chat-scroll")
                    .a11y_group(gpui::Role::List, "Messages")
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(self.scroll.handle())
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, window, cx| {
                        if this.scroll.on_scroll(event, window) {
                            cx.notify();
                        }
                    }))
                    .when(right, |view| view.flex_1())
                    .when(!right, |view| view.max_h(px(max_height)))
                    .child(content),
            )
            .when(show_recent, |view| {
                let recent_label = crate::i18n::t_resolved("Go to recent", cx);
                view.child(
                    div()
                        .absolute()
                        .bottom_3()
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .id("chat-go-to-recent")
                                .a11y_button(recent_label.text)
                                .a11y_language(recent_label.locale)
                                .h(px(32.))
                                .px_3()
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .gap_1()
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.accent)
                                .text_color(colors.accent_foreground)
                                .shadow(vec![shadow(1., 2., 0.05)])
                                .cursor_pointer()
                                .text_xs()
                                .line_height(px(16.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.scroll.scroll_to_bottom();
                                    cx.notify();
                                }))
                                .child(icon("ArrowDown01Icon.svg", 12., colors.accent_foreground))
                                .child(recent_label.text),
                        ),
                )
            })
    }

    fn queue_list(&self, colors: &Theme, cx: &mut Context<Self>) -> Option<Div> {
        if self.queue.is_empty() {
            return None;
        }
        Some(
            div().flex_shrink_0().px_3().pb(px(6.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(self.queue.iter().map(|queued| {
                        let (id, text) = (queued.id, &queued.text);
                        div()
                            .id(SharedString::from(format!("chat-queued-{id}")))
                            .a11y_text(text.clone())
                            .group("chat-queued")
                            .min_h(px(28.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .rounded(radius::FULL)
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.muted_foreground)
                            .hover(|style| style.bg(colors.muted.opacity(0.55)))
                            .child(icon(
                                "chat/ArrowTurnForwardIcon.svg",
                                14.,
                                colors.muted_foreground,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(text.clone())),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("chat-queued-remove-{id}")))
                                    .a11y_button(format!("Remove queued message: {text}"))
                                    .size(px(24.))
                                    .rounded(radius::FULL)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .opacity(0.65)
                                    .cursor_pointer()
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.remove_queued(id, cx)
                                        }),
                                    )
                                    .child(icon(
                                        "chat/TrashIcon.svg",
                                        14.,
                                        colors.muted_foreground,
                                    )),
                            )
                    })),
            ),
        )
    }

    fn composer_surface(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let colors = chat_theme(window);
        let right = self.mode == ChatMode::RightPanelOpen;
        let has_content = !self.draft_empty(cx);
        let busy = self.busy();
        let show_send = right || busy || has_content;
        let mic_label = crate::i18n::t_resolved("Start voice input", cx);
        let mic = div()
            .id("chat-voice")
            .size(px(28.))
            .rounded(radius::FULL)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(colors.muted))
            .a11y_button(mic_label.text)
            .a11y_language(mic_label.locale)
            .on_click(cx.listener(|this, _, _, cx| this.start_voice(cx)))
            .child(icon("chat/Mic01Icon.svg", 17., colors.muted_foreground));
        let send_label = crate::i18n::t_resolved("Send message", cx);
        let send = crate::i18n::locale_scope(
            "chat-send-locale",
            send_label.locale,
            div()
                .id("chat-send")
                .a11y_button(send_label.text)
                .a11y_disabled(!has_content)
                .size(px(28.))
                .rounded(radius::FULL)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .border_1()
                .when(!has_content, |view| view.border_color(colors.border))
                .when(has_content, |view| {
                    view.bg(colors.primary)
                        .border_color(rgb(0x57534e))
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.primary.opacity(0.9)))
                        .active(|style| style.bg(colors.primary.opacity(0.8)))
                })
                .on_click(cx.listener(|this, _, _, cx| this.submit_draft(cx)))
                .child(crate::application::toasts::keep_clear())
                .child(icon(
                    "chat/ArrowUp02Icon.svg",
                    15.,
                    if has_content {
                        colors.primary_foreground
                    } else {
                        colors.muted_foreground.opacity(0.6)
                    },
                )),
        )
        .into_any_element();
        let stop_label = crate::i18n::t_resolved("Stop response", cx);
        let stop = div()
            .id("chat-stop")
            .a11y_button(stop_label.text)
            .a11y_language(stop_label.locale)
            .size(px(28.))
            .rounded(radius::FULL)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(colors.accent))
            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
            .child(crate::application::toasts::keep_clear())
            .child(icon("chat/SquareIcon.svg", 14., colors.foreground));
        let voice = !matches!(self.voice, VoicePhase::Idle);
        let label = crate::i18n::t_resolved("Edit summary", cx);
        let label_room = 43.
            + f32::from(crate::application::toasts::text_width(
                &label.text.into(),
                px(12.),
                gpui::FontWeight::NORMAL,
                window,
                cx,
            ));
        let labeled_draft = self.panel_width(window) - DRAFT_INSETS - DRAFT_ACTIONS - label_room;
        let narrow = self.narrow(window) || !right && labeled_draft < MIN_DRAFT_WIDTH;
        let edit_room = match self.summary_edit_target(cx) {
            Some(_) if narrow => 32.,
            Some(_) => label_room,
            None => 0.,
        };
        let edit_summary =
            (has_content && !busy && !voice && self.summary_edit_target(cx).is_some()).then(|| {
                crate::i18n::locale_scope(
                    "chat-edit-summary-locale",
                    label.locale,
                    div()
                        .id("chat-edit-summary")
                        .a11y_button(label.text)
                        .h(px(28.))
                        .when(narrow, |view| view.w(px(28.)).justify_center())
                        .when(!narrow, |view| view.pl(px(8.)).pr(px(10.)))
                        .rounded(radius::FULL)
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .border_1()
                        .border_color(colors.border)
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.foreground)
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.muted))
                        .active(|style| style.bg(colors.muted.opacity(0.8)))
                        .on_click(cx.listener(|this, _, _, cx| this.submit_summary_edit(cx)))
                        .child(icon("chat/PencilIcon.svg", 14., colors.muted_foreground))
                        .when(!narrow, |view| view.child(label.text)),
                )
                .into_any_element()
            });
        let actions = if voice {
            self.voice_status(stop, send, show_send && !busy, &colors, cx)
        } else {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .relative()
                .min_w(px(60. + edit_room))
                .justify_end()
                .child(crate::application::toasts::keep_clear())
                .when(!busy, |view| view.child(mic))
                .when(busy, |view| view.child(stop))
                .children(edit_summary)
                .when(!busy && show_send, |view| view.child(send))
        };
        let indicator = self.sent.position().map(|(position, total)| {
            let position = position.to_string();
            let total = total.to_string();
            div()
                .pb_1()
                .px_4()
                .text_size(px(11.))
                .line_height(px(11.))
                .text_color(colors.muted_foreground)
                .child(crate::i18n::tf(
                    "History {0}/{1}",
                    &[("0", &position), ("1", &total)],
                    cx,
                ))
        });
        let max_height = if right {
            f32::from(window.viewport_size().height) * 0.4
        } else {
            144.
        };
        let padding = if right || voice {
            0.
        } else if has_content && !busy {
            DRAFT_ACTIONS + edit_room
        } else {
            42.
        };
        let notice = f32::from(crate::application::toasts::draft_inset(window, cx)) - PANEL_INSET;
        self.composer.update(cx, |composer, _| {
            composer.max_height = max_height;
            composer.padding_right = if right || voice {
                padding
            } else {
                padding.max(notice)
            };
            composer.paragraph_gap = if right { 4. } else { 0. };
        });
        let (field, _) = raised_field(is_dark(window));
        let surface = if right {
            field
                .rounded(radius::WRAPPING_FIELD)
                .flex()
                .flex_col()
                .pt_3()
                .pb_2()
                .pr(px(6.))
                .text_color(colors.card_foreground)
                .child(
                    div()
                        .mb_1()
                        .min_h_0()
                        .pr(px(10.))
                        .text_sm()
                        .line_height(px(20.))
                        .child(self.composer.clone()),
                )
                .child(div().flex().justify_end().child(actions))
        } else {
            field
                .rounded(radius::nested(px(PANEL_BOTTOM_RADIUS), px(PANEL_INSET)))
                .flex()
                .when(voice, |view| view.items_stretch().py_2())
                .when(!voice, |view| view.items_center().py(px(5.)))
                .max_h(px(160.))
                .overflow_hidden()
                .pr(px(5.))
                .text_color(colors.card_foreground)
                .child(
                    div()
                        .relative()
                        .flex()
                        .when(voice, |view| view.flex_col().items_stretch())
                        .when(!voice, |view| view.items_center())
                        .w_full()
                        .min_w_0()
                        .min_h(px(28.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .min_h(px(20.))
                                .text_sm()
                                .line_height(px(20.))
                                .child(self.composer.clone()),
                        )
                        .child(if voice {
                            actions.mt_2()
                        } else {
                            div().absolute().right_0().bottom_0().child(actions)
                        }),
                )
        };
        div()
            .relative()
            .min_w_0()
            .flex_shrink_0()
            .when(right, |view| view.px_2().pb_3())
            .when(!right, |view| {
                let padding = px(PANEL_INSET - 1.);
                view.px(padding).pb(padding)
            })
            .child(crate::application::toasts::keep_draft_clear())
            .children(indicator)
            .child(surface)
    }

    fn voice_status(
        &self,
        stop: Stateful<Div>,
        send: AnyElement,
        show_send: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let recording = match &self.voice {
            VoicePhase::Recording(_, started, _) => Some(*started),
            _ => None,
        };
        let busy = self.busy();
        let bars = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(3.))
            .overflow_hidden()
            .map(|view| match recording {
                Some(_) => view.children((0..voice::WAVEFORM.len()).map(|index| {
                    div()
                        .w(px(1.))
                        .rounded(radius::FULL)
                        .flex_shrink_0()
                        .bg(colors.muted_foreground.opacity(0.55))
                        .h(px(voice::bar_height(index, 0.)))
                        .with_animation(
                            ("chat-voice-bar", index),
                            Animation::new(Duration::from_millis(700)).repeat(),
                            move |bar, delta| bar.h(px(voice::bar_height(index, delta))),
                        )
                })),
                None => view.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.muted_foreground)
                        .child(spinner(
                            "chat-voice-processing",
                            14.,
                            colors.muted_foreground,
                        ))
                        .child(if matches!(self.voice, VoicePhase::Starting(..)) {
                            crate::i18n::t("Starting…", cx)
                        } else {
                            crate::i18n::t("Transcribing…", cx)
                        }),
                ),
            });
        let voice_stop_label = crate::i18n::t_resolved(
            if recording.is_some() {
                "Stop listening"
            } else if matches!(self.voice, VoicePhase::Starting(..)) {
                "Starting voice input"
            } else {
                "Transcribing voice input"
            },
            cx,
        );
        let stop_voice = crate::i18n::locale_scope(
            "chat-voice-stop-locale",
            voice_stop_label.locale,
            div()
                .id("chat-voice-stop")
                .a11y_button(voice_stop_label.text)
                .a11y_disabled(recording.is_none())
                .size(px(28.))
                .rounded(radius::FULL)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .bg(colors.muted)
                .text_color(colors.foreground)
                .when(recording.is_none(), |view| view.opacity(0.6))
                .when(recording.is_some(), |view| {
                    view.cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.stop_voice(cx)))
                })
                .child(crate::application::toasts::keep_clear())
                .child(match recording {
                    Some(_) => {
                        icon("chat/SquareIcon.svg", 12., colors.foreground).into_any_element()
                    }
                    None => spinner("chat-voice-stop-spinner", 14., colors.foreground)
                        .into_any_element(),
                }),
        );
        div()
            .flex()
            .w_full()
            .min_h(px(28.))
            .items_center()
            .gap_2()
            .child(bars)
            .children(recording.map(|started| {
                div()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(colors.muted_foreground)
                    .child(VoicePhase::elapsed(started))
            }))
            .child(stop_voice)
            .when(busy, |view| view.child(stop))
            .when(!busy && show_send, |view| view.child(send))
    }

    fn fullscreen_table(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, header, rows) = self.markdown.fullscreen.as_ref()?;
        let colors = theme(window);
        let style = markdown::Style {
            colors: Self::markdown_colors(colors, window),
            mono: monospace_font(cx),
            chat: cx.weak_entity(),
            menu: self.markdown.menu.clone(),
            copied: self.markdown.copied.clone(),
            selection: Some(self.markdown.fullscreen_selection.render()),
            streaming: false,
            locale: crate::i18n::current_locale(cx),
        };
        let viewport = window.viewport_size();
        Some(
            deferred(
                anchored().position(point(px(0.), px(0.))).child(
                    div()
                        .id("chat-table-fullscreen")
                        .a11y_dialog("Table")
                        .occlude()
                        .w(viewport.width)
                        .h(viewport.height)
                        .flex()
                        .flex_col()
                        .bg(colors.background)
                        .text_color(colors.foreground)
                        .text_sm()
                        .line_height(px(20.))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                                this.markdown.menu = None;
                                if this.markdown.fullscreen_selection.press(
                                    event.position,
                                    event.click_count,
                                    event.modifiers.shift,
                                    window,
                                ) {
                                    this.focus.focus(window, cx);
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_move(cx.listener(
                            |this, event: &gpui::MouseMoveEvent, window, cx| {
                                if event.pressed_button != Some(MouseButton::Left) {
                                    if this.markdown.fullscreen_selection.finish_drag() {
                                        cx.notify();
                                    }
                                } else if this
                                    .markdown
                                    .fullscreen_selection
                                    .drag(event.position, window)
                                {
                                    cx.notify();
                                }
                            },
                        ))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                                let dragged = this.markdown.fullscreen_selection.finish_drag();
                                if !dragged
                                    && let Some(url) = this
                                        .markdown
                                        .fullscreen_selection
                                        .take_clicked_link(event.position, window)
                                    && markdown::opens_externally(&url)
                                {
                                    this.markdown.fullscreen_selection.schedule_activation(
                                        cx,
                                        move |_, cx| {
                                            cx.open_url(&url);
                                        },
                                    );
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_up_out(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.markdown.fullscreen_selection.finish_drag();
                                this.markdown.fullscreen_selection.clear_pending_click();
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_1()
                                .p_4()
                                .child(markdown::table_controls(id, header, rows, &style))
                                .child({
                                    let close_label = crate::i18n::t_resolved("Close", cx);
                                    div()
                                        .id("chat-table-fullscreen-close")
                                        .a11y_button(close_label.text)
                                        .a11y_language(close_label.locale)
                                        .group("chat-table-fullscreen-close")
                                        .p_1()
                                        .rounded(radius::FULL)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(colors.muted))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.markdown.close_fullscreen();
                                            cx.notify();
                                        }))
                                        .child(
                                            icon("chat/XIcon.svg", 20., colors.muted_foreground)
                                                .group_hover(
                                                    "chat-table-fullscreen-close",
                                                    |style| style.text_color(colors.foreground),
                                                ),
                                        )
                                }),
                        )
                        .child(
                            div()
                                .id("chat-table-fullscreen-body")
                                .flex_1()
                                .w_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_scroll()
                                .px_4()
                                .pb_4()
                                .child(
                                    markdown::table(header, rows, &style, id, radius::LG)
                                        .w_full()
                                        .min_w(px(markdown::table_min_width(header, rows) + 2.))
                                        .rounded(radius::LG)
                                        .border_1()
                                        .border_color(colors.border),
                                ),
                        )
                        .child(self.markdown.fullscreen_selection.paint_boundary()),
                ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = chat_theme(window);
        let right = self.mode == ChatMode::RightPanelOpen;
        self.markdown.selection.prepare_render();
        if self.markdown.fullscreen.is_some() {
            self.markdown.fullscreen_selection.prepare_render();
        } else {
            self.markdown.fullscreen_selection.reset();
        }
        if self.focus_composer && self.model_ready(cx) == Some(true) {
            self.focus_composer = false;
            gpui::Focusable::focus_handle(self.composer.read(cx), cx).focus(window, cx);
        }
        let chat_label = crate::i18n::t_resolved("Chat", cx);
        div()
            .id("chat")
            .a11y_group(gpui::Role::Complementary, chat_label.text)
            .a11y_language(chat_label.locale)
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_hidden()
            .when(right, |view| {
                view.relative()
                    .size_full()
                    .child(crate::application::toasts::keep_beside())
            })
            .when(!right, |view| view.max_h_full())
            .text_color(colors.card_foreground)
            .on_drop(
                cx.listener(|this, drag: &crate::editor::drop::SessionDrag, _, cx| {
                    this.add_dropped_session(drag.id.clone(), cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.markdown.press(
                        event.position,
                        event.click_count,
                        event.modifiers.shift,
                        window,
                    ) {
                        this.focus.focus(window, cx);
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        if this.markdown.finish_drag() {
                            cx.notify();
                        }
                    } else if this.markdown.drag(event.position, window) {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                    let dragged = this.markdown.finish_drag();
                    if !dragged
                        && let Some(url) = this
                            .markdown
                            .selection
                            .take_clicked_link(event.position, window)
                        && markdown::opens_externally(&url)
                    {
                        this.markdown
                            .selection
                            .schedule_activation(cx, move |_, cx| {
                                cx.open_url(&url);
                            });
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.markdown.finish_drag();
                    this.markdown.selection.clear_pending_click();
                    cx.notify();
                }),
            )
            .when(self.history_open, |view| {
                view.capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        this.set_history_open(false, cx);
                        cx.stop_propagation();
                    }
                }))
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let key = event.keystroke.key.as_str();
                if modifiers.secondary(cx) && !modifiers.alt && !modifiers.shift {
                    if key == "c" {
                        if let Some(text) = this.markdown.selected_text() {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                            cx.stop_propagation();
                        }
                        return;
                    }
                    if key == "a" && this.focus.is_focused(window) {
                        if this.markdown.active_selection_mut().select_all() {
                            cx.stop_propagation();
                            cx.notify();
                        }
                        return;
                    }
                }
                if key != "escape" || modifiers.secondary(cx) || modifiers.alt || modifiers.shift {
                    return;
                }
                if this.markdown.fullscreen.is_some() {
                    if this.markdown.fullscreen_selection.clear() {
                        cx.notify();
                    } else {
                        this.markdown.close_fullscreen();
                        cx.notify();
                    }
                } else if this.markdown.selection.clear() {
                    cx.notify();
                } else {
                    this.event(ChatEvent::Close, window, cx);
                }
                cx.stop_propagation();
            }))
            .child(self.toolbar(window, cx))
            .child(self.body(window, cx))
            .child(self.markdown.selection.paint_boundary())
            .when(self.model_ready(cx) == Some(true), |view| {
                view.children(self.queue_list(&colors, cx))
                    .child(self.composer_surface(window, cx))
            })
            .children(self.fullscreen_table(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_history_rewinds_the_clock_and_turns_the_chevron_up() {
        let (closed, down) = history_rotations(0.);
        let (quarter, _) = history_rotations(0.25);
        let (_, halfway) = history_rotations(0.5);
        let (open, up) = history_rotations(1.);
        assert_eq!(closed, Transformation::default());
        assert_eq!(quarter, Transformation::rotate(gpui::radians(-PI / 2.)));
        assert_eq!(open, closed);
        assert_eq!(down, Transformation::default());
        assert_eq!(halfway, Transformation::rotate(gpui::radians(PI / 2.)));
        assert_eq!(up, Transformation::rotate(gpui::radians(PI)));
    }
}
