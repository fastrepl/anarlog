use std::{cell::RefCell, rc::Rc, time::Duration};

use gpui::{
    Animation, AnimationExt, App, BoxShadow, Context, EventEmitter, HighlightStyle, Hsla,
    IndentAdjustment, LineFragment, Pixels, Render, ScrollHandle, SharedString, Size, StyledText,
    TextRun, TextStyle, Window, WindowTextSystem, canvas, div, linear_color_stop, linear_gradient,
    point, prelude::*, px, rgb,
};

use super::controller::Phase;
use crate::meeting::floating::{
    ACCENT, EXPANDED_PADDING, FloatingDrag, floating_drag_canvas, icon,
};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{Theme, radius, theme};

pub const BAR_WIDTH: f32 = 356.;
pub const BAR_HEIGHT: f32 = 40.;
const COLLAPSED_WIDTH: f32 = 72.;
const CANCEL_WIDTH: f32 = 40.;
const LEVEL_WIDTH: f32 = 64.;
const TEXT_INSET: f32 = 12.;
const TEXT_GAP: f32 = 4.;
const TEXT_SIZE: f32 = 14.;
const LINE_HEIGHT: f32 = 20.;
const ERROR_LINES: usize = 4;
const TRANSCRIPT_HEIGHT: f32 = 220.;
const FADE_WIDTH: f32 = 24.;
const EXPAND_SIZE: f32 = 24.;
const EXPAND_INSET: f32 = 4.;
const EXPAND_SPACE: f32 = TEXT_GAP + EXPAND_SIZE + EXPAND_INSET - TEXT_INSET;
pub const SHADOW_X: f32 = 20.;
pub const SHADOW_TOP: f32 = 12.;
pub const SHADOW_BOTTOM: f32 = 24.;
const COLUMNS: usize = 7;
const ROWS: usize = 4;
const DOT: f32 = 4.;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Panel {
    pub owner: String,
    pub phase: Phase,
    pub amplitude: f32,
    pub microphone: String,
    pub text: String,
    pub partial: String,
    pub preview_enabled: bool,
    pub preview_unavailable: bool,
    pub expanded: bool,
    pub shortcut: String,
    pub hands_free: bool,
    pub error: Option<String>,
}

impl Panel {
    pub fn placeholder(&self) -> &'static str {
        if self.preview_unavailable {
            "Live preview is unavailable. Your text will appear when you finish."
        } else if !self.preview_enabled {
            "Enable Live transcript preview in Settings → Dictation to see words as you speak."
        } else {
            match self.phase {
                Phase::Transcribing => "Finishing…",
                Phase::Starting => "Starting…",
                _ => "Listening…",
            }
        }
    }

    fn words(&self) -> String {
        self.text
            .split_whitespace()
            .chain(self.partial.split_whitespace())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn shows_words(&self) -> bool {
        self.preview_enabled
            && !self.preview_unavailable
            && self.phase == Phase::Recording
            && !self.words().is_empty()
    }

    fn can_expand(&self) -> bool {
        self.error.is_none()
            && self.preview_enabled
            && matches!(self.phase, Phase::Recording | Phase::Transcribing)
    }

    fn expanded_view(&self) -> bool {
        self.expanded && self.can_expand()
    }

    pub fn hint(&self, cx: &App) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        match self.phase {
            Phase::Idle | Phase::Starting => crate::i18n::t("Starting…", cx).to_owned(),
            Phase::Transcribing => crate::i18n::t("Finishing…", cx).to_owned(),
            Phase::Recording => self.recording_hint(cx),
        }
    }

    fn recording_hint(&self, cx: &App) -> String {
        if self.shortcut.is_empty() {
            crate::i18n::t("Listening…", cx).to_owned()
        } else if self.hands_free {
            crate::i18n::tf("Press {key} to finish", &[("key", &self.shortcut)], cx)
        } else {
            crate::i18n::tf("Release {key} to finish", &[("key", &self.shortcut)], cx)
        }
    }
}

pub fn size(panel: &Panel, cx: &App) -> Size<Pixels> {
    size_within(panel, super::window::available_width(cx), cx)
}

fn size_within(panel: &Panel, available: Option<Pixels>, cx: &App) -> Size<Pixels> {
    let bar_width = bar_width(panel, available, cx);
    let transcript = if panel.expanded_view() {
        TRANSCRIPT_HEIGHT
    } else {
        0.
    };
    gpui::size(
        px(bar_width + SHADOW_X * 2.),
        px(SHADOW_TOP + transcript + bar_height(error_lines(panel, bar_width, cx)) + SHADOW_BOTTOM),
    )
}

fn bar_width(panel: &Panel, available: Option<Pixels>, cx: &App) -> f32 {
    let text = shaped_width(
        &WindowTextSystem::new(cx.text_system().clone()),
        panel.recording_hint(cx),
    );
    let wanted = text.as_f32().ceil() + EXPAND_SPACE + BAR_WIDTH - text_width(BAR_WIDTH);
    let available = available.map_or(f32::INFINITY, |width| {
        (width.as_f32() / crate::zoom::factor(cx) - SHADOW_X * 2.).floor()
    });
    wanted.min(available).max(BAR_WIDTH)
}

fn shaped_width(text_system: &WindowTextSystem, text: String) -> Pixels {
    let run = TextRun {
        len: text.len(),
        font: TextStyle::default().font(),
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    text_system
        .shape_line(text.into(), px(TEXT_SIZE), &[run], None)
        .width
}

fn error_lines(panel: &Panel, bar_width: f32, cx: &App) -> usize {
    let Some(error) = &panel.error else {
        return 1;
    };
    let mut wrapper = cx
        .text_system()
        .line_wrapper(TextStyle::default().font(), px(TEXT_SIZE));
    let width = px(text_width(bar_width));
    let lines: usize = error
        .lines()
        .map(|line| {
            let fragments = [LineFragment::text(line)];
            wrapper
                .wrap_line(&fragments, width, IndentAdjustment::NoIndent)
                .count()
                + 1
        })
        .sum();
    lines.clamp(1, ERROR_LINES)
}

fn bar_height(error_lines: usize) -> f32 {
    if error_lines <= 1 {
        BAR_HEIGHT
    } else {
        error_lines as f32 * LINE_HEIGHT + TEXT_INSET * 2. - 4.
    }
}

fn text_width(bar_width: f32) -> f32 {
    bar_width - CANCEL_WIDTH - LEVEL_WIDTH - 2. - TEXT_INSET * 2.
}

pub enum BarEvent {
    Cancel,
    Finish,
    ToggleExpanded,
}

pub struct DictationBar {
    panel: Panel,
    available: Option<Pixels>,
    hovered: bool,
    stop_hovered: bool,
    pinned: bool,
    scroll: ScrollHandle,
    drag: Rc<RefCell<FloatingDrag>>,
}

impl EventEmitter<BarEvent> for DictationBar {}

struct Colors {
    surface: Hsla,
    border: Hsla,
    content: Hsla,
    muted: Hsla,
    hover: Hsla,
    error: Hsla,
    live: Hsla,
    ambient: Hsla,
    contact: Hsla,
}

impl Colors {
    fn new(theme: &Theme, dark: bool) -> Self {
        Self {
            surface: theme.app_floating_panel,
            border: theme.app_floating_border,
            content: theme.foreground,
            muted: theme.muted_foreground,
            hover: theme.accent,
            error: theme.alert_foreground,
            live: rgb(ACCENT).into(),
            ambient: gpui::black().opacity(if dark { 0.38 } else { 0.14 }),
            contact: gpui::black().opacity(if dark { 0.26 } else { 0.08 }),
        }
    }
}

fn level_grid(amplitude: f32, muted: Hsla, live: Hsla) -> impl IntoElement {
    let voice = amplitude.clamp(0., 1.).sqrt();
    let quiet = muted.opacity(0.3);
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let cell = gpui::size(
                bounds.size.width / COLUMNS as f32,
                bounds.size.height / ROWS as f32,
            );
            let center = (COLUMNS as f32 - 1.) / 2.;
            for column in 0..COLUMNS {
                let distance = (column as f32 - center).abs() / center;
                let level = (voice * (1. - distance * 0.4)).clamp(0., 1.);
                for row in 0..ROWS {
                    let from_bottom = (ROWS - 1 - row) as f32;
                    let fill = (level * ROWS as f32 - from_bottom).clamp(0., 1.);
                    let color = if fill > 0. {
                        live.opacity(0.35 + fill * 0.65)
                    } else {
                        quiet
                    };
                    let origin = point(
                        bounds.left() + cell.width * column as f32 + (cell.width - px(DOT)) / 2.,
                        bounds.top() + cell.height * row as f32 + (cell.height - px(DOT)) / 2.,
                    );
                    window.paint_quad(radius::pill_fill(
                        gpui::Bounds::new(origin, gpui::size(px(DOT), px(DOT))),
                        color,
                    ));
                }
            }
        },
    )
    .w(px(LEVEL_WIDTH - 8.))
    .h(px(BAR_HEIGHT - 8.))
}

fn sweep_grid(time: f32, content: Hsla, muted: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let cell = gpui::size(
                bounds.size.width / COLUMNS as f32,
                bounds.size.height / ROWS as f32,
            );
            let crest = -2. + (time / 1.2).rem_euclid(1.) * (COLUMNS as f32 + 4.);
            for column in 0..COLUMNS {
                for row in 0..ROWS {
                    let distance = column as f32 + row as f32 * 0.25 - crest;
                    let glow = (-distance * distance / 1.5).exp();
                    let color = if glow > 0.5 { content } else { muted };
                    let origin = point(
                        bounds.left() + cell.width * column as f32 + (cell.width - px(DOT)) / 2.,
                        bounds.top() + cell.height * row as f32 + (cell.height - px(DOT)) / 2.,
                    );
                    window.paint_quad(radius::pill_fill(
                        gpui::Bounds::new(origin, gpui::size(px(DOT), px(DOT))),
                        color.opacity(0.25 + glow * 0.75),
                    ));
                }
            }
        },
    )
    .w(px(LEVEL_WIDTH - 8.))
    .h(px(BAR_HEIGHT - 8.))
}

fn quiet_grid(muted: Hsla) -> impl IntoElement {
    let quiet = muted.opacity(0.45);
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let cell = gpui::size(
                bounds.size.width / COLUMNS as f32,
                bounds.size.height / ROWS as f32,
            );
            for column in 0..COLUMNS {
                for row in 0..ROWS {
                    let origin = point(
                        bounds.left() + cell.width * column as f32 + (cell.width - px(DOT)) / 2.,
                        bounds.top() + cell.height * row as f32 + (cell.height - px(DOT)) / 2.,
                    );
                    window.paint_quad(radius::pill_fill(
                        gpui::Bounds::new(origin, gpui::size(px(DOT), px(DOT))),
                        quiet,
                    ));
                }
            }
        },
    )
    .w(px(LEVEL_WIDTH - 8.))
    .h(px(BAR_HEIGHT - 8.))
}

fn looping(
    id: &'static str,
    period: f32,
    still: bool,
    element: gpui::Div,
    paint: impl Fn(gpui::Div, f32) -> gpui::Div + 'static,
) -> gpui::AnyElement {
    if still {
        return paint(element, period / 2.).into_any_element();
    }
    element
        .with_animation(
            id,
            Animation::new(Duration::from_secs_f32(period)).repeat(),
            move |element, delta| paint(element, delta * period),
        )
        .into_any_element()
}

fn back_out(t: f32) -> f32 {
    let overshoot = 1.4;
    let t = t - 1.;
    t * t * ((overshoot + 1.) * t + overshoot) + 1.
}

impl DictationBar {
    pub fn new(panel: Panel) -> Self {
        Self {
            panel,
            available: None,
            hovered: false,
            stop_hovered: false,
            pinned: true,
            scroll: ScrollHandle::new(),
            drag: Rc::new(RefCell::new(FloatingDrag::default())),
        }
    }

    pub fn set(&mut self, panel: Panel, cx: &mut Context<Self>) {
        if panel == self.panel {
            return;
        }
        let words_changed = panel.text != self.panel.text || panel.partial != self.panel.partial;
        if panel.expanded && !self.panel.expanded {
            self.pinned = true;
        }
        if panel.phase != Phase::Recording || panel.error.is_some() {
            self.stop_hovered = false;
        }
        self.panel = panel;
        if self.pinned && words_changed {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    fn overflowing(&self, words: String, bar_width: f32, window: &Window) -> bool {
        let available = text_width(bar_width)
            - if self.panel.can_expand() {
                EXPAND_SPACE
            } else {
                0.
            };
        shaped_width(window.text_system(), words) > px(available)
    }

    fn live_words(&self, overflowing: bool, colors: &Colors) -> impl IntoElement {
        let words = self.panel.words();
        let parts: Vec<&str> = words.split(' ').collect();
        let mut line = String::new();
        let mut highlights = Vec::new();
        for (index, word) in parts.iter().enumerate() {
            if index > 0 {
                line.push(' ');
            }
            let start = line.len();
            line.push_str(word);
            let age = (parts.len() - index - 1) as f32;
            highlights.push((
                start..line.len(),
                HighlightStyle {
                    fade_out: Some((age * 0.1).min(0.7)),
                    ..HighlightStyle::default()
                },
            ));
        }
        let surface = colors.surface;
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .items_center()
            .when(overflowing, |view| view.justify_end())
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(colors.content)
                    .whitespace_nowrap()
                    .child(StyledText::new(line).with_highlights(highlights)),
            )
            .when(overflowing, |view| {
                view.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(FADE_WIDTH))
                        .bg(linear_gradient(
                            90.,
                            linear_color_stop(surface, 0.),
                            linear_color_stop(surface.opacity(0.), 1.),
                        )),
                )
            })
    }

    fn expand_button(&self, colors: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let expanded = self.panel.expanded;
        let hover = colors.hover;
        div()
            .id("dictation-expand")
            .a11y_button(if expanded {
                "Collapse transcript"
            } else {
                "Expand transcript"
            })
            .a11y_language(crate::i18n::SOURCE_LOCALE)
            .aria_expanded(expanded)
            .flex_shrink_0()
            .size(px(EXPAND_SIZE))
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .opacity(if expanded { 1. } else { 0.7 })
            .hover(move |style| style.bg(hover).opacity(1.))
            .child(icon(
                if expanded {
                    "meeting/ArrowShrinkIcon.svg"
                } else {
                    "meeting/ArrowExpandIcon.svg"
                },
                12.,
                colors.muted,
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.drag.borrow().suppressing_click() {
                    return;
                }
                cx.emit(BarEvent::ToggleExpanded);
            }))
    }

    fn transcript(&self, colors: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = &self.panel;
        let has_words = !panel.text.is_empty() || !panel.partial.is_empty();
        let (text, highlight): (SharedString, _) = if !has_words {
            let placeholder = match panel.placeholder() {
                "Starting…" => crate::i18n::t("Starting…", cx),
                "Listening…" => crate::i18n::t("Listening…", cx),
                "Finishing…" => crate::i18n::t("Finishing…", cx),
                other => other,
            };
            (placeholder.into(), 0..placeholder.len())
        } else {
            let separator = if panel.text.is_empty() || panel.partial.is_empty() {
                ""
            } else {
                " "
            };
            let line = format!("{}{separator}{}", panel.text, panel.partial);
            let partial = line.len() - panel.partial.len()..line.len();
            (line.into(), partial)
        };
        let content = colors.content;
        let chip_bg = colors.surface;
        let chip_border = colors.border;
        div()
            .relative()
            .w_full()
            .h(px(TRANSCRIPT_HEIGHT))
            .flex_shrink_0()
            .border_b_1()
            .border_color(colors.border)
            .p(px(EXPANDED_PADDING))
            .child(
                div()
                    .id("dictation-transcript")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll(cx.listener(|this, _, _, cx| {
                        let pinned = this.scroll.max_offset().y + this.scroll.offset().y < px(20.);
                        if this.pinned != pinned {
                            this.pinned = pinned;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
                            .px(px(4.))
                            .text_size(px(15.))
                            .line_height(px(23.))
                            .text_color(content)
                            .child(StyledText::new(text).with_highlights([(
                                highlight,
                                HighlightStyle {
                                    fade_out: Some(0.4),
                                    ..HighlightStyle::default()
                                },
                            )])),
                    ),
            )
            .when(!self.pinned && has_words, |view| {
                view.child(
                    div()
                        .absolute()
                        .bottom(px(EXPANDED_PADDING))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .id("dictation-bottom")
                                .a11y_button("Go to bottom")
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .px(px(12.))
                                .py(px(7.))
                                .rounded(radius::FULL)
                                .bg(chip_bg)
                                .border_1()
                                .border_color(chip_border)
                                .text_color(content)
                                .text_size(px(11.))
                                .font_weight(crate::ui::theme::MEDIUM)
                                .cursor_pointer()
                                .child(icon("meeting/ArrowDown02Icon.svg", 10., content))
                                .child("Go to bottom")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.drag.borrow().suppressing_click() {
                                        return;
                                    }
                                    this.pinned = true;
                                    this.scroll.scroll_to_bottom();
                                    cx.notify();
                                })),
                        ),
                )
            })
    }

    fn row(
        &self,
        hint: String,
        overflowing: bool,
        bar_width: f32,
        reduce_motion: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let panel = &self.panel;
        let failed = panel.error.is_some();
        let recording = panel.phase == Phase::Recording && !failed;
        let transcribing = panel.phase == Phase::Transcribing && !failed;
        let hover = colors.hover;
        let expanded = panel.expanded_view();
        let corner = radius::XL - px(1.);
        let divider = || div().w(px(1.)).h_full().flex_shrink_0().bg(colors.border);
        let cancel = div()
            .id("dictation-cancel")
            .a11y_button(if failed {
                "Dismiss"
            } else {
                "Cancel dictation"
            })
            .a11y_language(crate::i18n::SOURCE_LOCALE)
            .w(px(CANCEL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .rounded_bl(corner)
            .when(!expanded, |view| view.rounded_tl(corner))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon("product/XIcon.svg", 12., colors.muted))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.drag.borrow().suppressing_click() {
                    return;
                }
                cx.emit(BarEvent::Cancel);
            }));
        let expandable =
            panel.can_expand() && (self.hovered || panel.expanded || !panel.words().is_empty());
        let center = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl(px(TEXT_INSET))
            .pr(px(if expandable { EXPAND_INSET } else { TEXT_INSET }))
            .flex()
            .items_center()
            .gap(px(TEXT_GAP))
            .child(
                div()
                    .id("dictation-status")
                    .a11y_status(hint.clone(), failed)
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .map(|view| {
                        if failed {
                            view.py(px(TEXT_INSET - 2.)).child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(colors.error)
                                    .line_clamp(ERROR_LINES)
                                    .child(hint),
                            )
                        } else if panel.shows_words() && !expanded {
                            view.child(self.live_words(overflowing, colors))
                        } else {
                            view.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(colors.muted)
                                    .truncate()
                                    .child(hint),
                            )
                        }
                    }),
            )
            .when(expandable, |view| {
                view.child(self.expand_button(colors, cx))
            });
        let stop_hovered = self.stop_hovered && recording;
        let live = colors.live;
        let trailing = div()
            .id("dictation-done")
            .a11y_button(if transcribing {
                "Finishing dictation"
            } else {
                "Stop dictation"
            })
            .a11y_disabled_language(!recording, crate::i18n::SOURCE_LOCALE)
            .w(px(LEVEL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .rounded_br(corner)
            .when(!expanded, |view| view.rounded_tr(corner))
            .flex()
            .items_center()
            .justify_center()
            .when(stop_hovered, |view| view.bg(hover))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.stop_hovered = *hovered;
                cx.notify();
            }))
            .when(recording, |view| {
                view.cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.drag.borrow().suppressing_click() {
                            return;
                        }
                        cx.emit(BarEvent::Finish);
                    }))
            })
            .map(|view| {
                if failed {
                    view.child(quiet_grid(colors.muted))
                } else if transcribing {
                    let content = colors.content;
                    let muted = colors.muted;
                    view.child(looping(
                        "dictation-sweep",
                        1.2,
                        reduce_motion,
                        div(),
                        move |frame, time| frame.child(sweep_grid(time, content, muted)),
                    ))
                } else if stop_hovered {
                    view.child(div().size(px(11.)).rounded(radius::XS).bg(live))
                } else {
                    view.child(level_grid(panel.amplitude, colors.muted, live))
                }
            });
        div()
            .w(px(bar_width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .items_stretch()
            .child(cancel)
            .child(divider())
            .child(center)
            .child(divider())
            .child(trailing)
    }
}

impl Render for DictationBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dark = crate::ui::theme::is_dark(window);
        let colors = Colors::new(&theme(window), dark);
        if self.available.is_none() {
            self.available = super::window::available_width(cx);
        }
        let bar_width = bar_width(&self.panel, self.available, cx);
        let container = size_within(&self.panel, self.available, cx);
        if window.viewport_size() != container {
            window.defer(cx, move |window, _| {
                if !crate::platform::windows::resize_x11_floating_panel(window, container) {
                    window.resize(container);
                }
            });
        }
        let reduce_motion = cx.reduce_motion();
        let collapsed = self.panel.phase == Phase::Starting && self.panel.error.is_none();
        let words = self.panel.words();
        let overflowing = self.panel.shows_words()
            && !self.panel.expanded_view()
            && self.overflowing(words, bar_width, window);
        let hint = self.panel.hint(cx);
        let dictation_label = crate::i18n::t_resolved("Dictation", cx);
        let height = bar_height(error_lines(&self.panel, bar_width, cx));
        let shadows = vec![
            BoxShadow {
                color: colors.ambient,
                offset: point(px(0.), px(8.)),
                blur_radius: px(20.),
                spread_radius: px(-4.),
                inset: false,
            },
            BoxShadow {
                color: colors.contact,
                offset: point(px(0.), px(1.)),
                blur_radius: px(3.),
                spread_radius: px(0.),
                inset: false,
            },
        ];
        let card = div()
            .flex_shrink_0()
            .overflow_hidden()
            .rounded(radius::XL)
            .bg(colors.surface)
            .border_1()
            .border_color(colors.border)
            .shadow(shadows)
            .flex()
            .flex_col()
            .items_center()
            .text_size(px(TEXT_SIZE))
            .line_height(px(LINE_HEIGHT));
        let card = if collapsed {
            let muted = colors.muted;
            card.id("dictation-starting")
                .a11y_status(hint.clone(), false)
                .w(px(COLLAPSED_WIDTH))
                .h(px(height))
                .justify_center()
                .child(looping(
                    "dictation-breathing",
                    1.2,
                    reduce_motion,
                    div(),
                    move |frame, time| {
                        let wave = (time / 1.2 * std::f32::consts::TAU).cos() * 0.5 + 0.5;
                        frame.opacity(0.5 + wave * 0.5).child(quiet_grid(muted))
                    },
                ))
                .into_any_element()
        } else {
            let card = card
                .when(self.panel.expanded_view(), |card| {
                    card.child(self.transcript(&colors, cx))
                })
                .child(
                    div()
                        .w(px(bar_width))
                        .h(px(height))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(self.row(hint, overflowing, bar_width, reduce_motion, &colors, cx)),
                );
            if reduce_motion || self.panel.error.is_some() {
                card.w(px(bar_width)).into_any_element()
            } else {
                card.with_animation(
                    "dictation-open",
                    Animation::new(Duration::from_millis(400)).with_easing(back_out),
                    move |card, delta| {
                        card.w(px(COLLAPSED_WIDTH + (bar_width - COLLAPSED_WIDTH) * delta))
                    },
                )
                .into_any_element()
            }
        };
        crate::i18n::locale_scope(
            "dictation-locale-root",
            crate::i18n::SOURCE_LOCALE,
            div()
                .id("dictation-bar")
                .a11y_group(gpui::Role::Toolbar, dictation_label.text)
                .a11y_language(dictation_label.locale)
                .size_full()
                .relative()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.hovered = *hovered;
                    cx.notify();
                }))
                .child(floating_drag_canvas(self.drag.clone()))
                .child(
                    div()
                        .size_full()
                        .pt(px(SHADOW_TOP))
                        .pb(px(SHADOW_BOTTOM))
                        .px(px(SHADOW_X))
                        .flex()
                        .flex_col()
                        .justify_end()
                        .items_center()
                        .child(card),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording() -> Panel {
        Panel {
            phase: Phase::Recording,
            shortcut: "⌥Space".into(),
            ..Panel::default()
        }
    }

    #[gpui::test]
    fn hint_names_the_key_that_finishes_this_dictation(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert_eq!(recording().hint(cx), "Release ⌥Space to finish");
            let hands_free = Panel {
                hands_free: true,
                ..recording()
            };
            assert_eq!(hands_free.hint(cx), "Press ⌥Space to finish");
            let failed = Panel {
                error: Some("No speech detected. Please try again.".into()),
                ..recording()
            };
            assert_eq!(failed.hint(cx), "No speech detected. Please try again.");
        });
    }

    #[gpui::test]
    fn the_bar_fits_the_whole_hint_without_leaving_the_display(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let display = cx.primary_display().unwrap().visible_bounds().size;
            let bar_width = |panel: &Panel, cx: &App| bar_width(panel, Some(display.width), cx);
            let short = Panel {
                shortcut: "F5".into(),
                ..recording()
            };
            assert_eq!(bar_width(&short, cx), BAR_WIDTH);
            let long = Panel {
                shortcut: "Ctrl+Alt+Shift+Super+Space".into(),
                preview_enabled: true,
                ..recording()
            };
            let width = bar_width(&long, cx);
            let hint = shaped_width(
                &WindowTextSystem::new(cx.text_system().clone()),
                long.hint(cx),
            );
            assert!(text_width(width) - EXPAND_SPACE >= hint.as_f32());
            for panel in [
                Panel {
                    phase: Phase::Starting,
                    ..long.clone()
                },
                Panel {
                    expanded: true,
                    ..long.clone()
                },
                Panel {
                    phase: Phase::Transcribing,
                    ..long.clone()
                },
                Panel {
                    error: Some("Microphone access is off.".into()),
                    ..long.clone()
                },
            ] {
                assert_eq!(bar_width(&panel, cx), width);
            }
            let endless = Panel {
                shortcut: long.shortcut.repeat(20),
                ..long
            };
            assert_eq!(size(&endless, cx).width, display.width);
        });
    }

    #[gpui::test]
    fn the_bar_keeps_the_width_of_the_display_it_opened_on(cx: &mut gpui::TestAppContext) {
        let long = Panel {
            shortcut: "Ctrl+Alt+Shift+Super+Space".repeat(20),
            ..recording()
        };
        let opened_on = px(500.);
        let bar = cx.add_window(|_, _| DictationBar {
            available: Some(opened_on),
            ..DictationBar::new(long.clone())
        });
        cx.run_until_parked();
        let width = |cx: &mut gpui::TestAppContext| {
            bar.update(cx, |_, window, _| window.bounds().size.width)
                .unwrap()
        };
        assert_eq!(width(cx), opened_on);
        bar.update(cx, |bar, _, cx| {
            bar.set(
                Panel {
                    phase: Phase::Transcribing,
                    ..long
                },
                cx,
            )
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(width(cx), opened_on);
        assert!(
            cx.update(|cx| cx.primary_display().unwrap().visible_bounds().size.width) > opened_on
        );
    }

    #[gpui::test]
    fn the_transcript_expands_only_while_live_preview_runs(cx: &mut gpui::TestAppContext) {
        let size = |panel: &Panel| cx.update(|cx| size(panel, cx));
        let preview = Panel {
            preview_enabled: true,
            expanded: true,
            ..recording()
        };
        assert!(size(&preview).height > size(&recording()).height);
        let off = Panel {
            preview_enabled: false,
            ..preview.clone()
        };
        assert_eq!(size(&off), size(&recording()));
        let failed = Panel {
            error: Some("Microphone access is off.".into()),
            ..preview
        };
        assert_eq!(size(&failed), size(&recording()));
    }
}
