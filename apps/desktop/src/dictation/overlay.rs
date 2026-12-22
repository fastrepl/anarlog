use std::{cell::RefCell, rc::Rc, time::Duration};

use gpui::{
    Animation, AnimationExt, App, BoxShadow, Context, EventEmitter, Font, HighlightStyle, Hsla,
    IndentAdjustment, LineFragment, Render, ScrollHandle, SharedString, Size, StyledText, TextRun,
    TextStyle, Window, canvas, div, linear_color_stop, linear_gradient, point, prelude::*, px, rgb,
};

use super::controller::Phase;
use crate::i18n::LocalizedText;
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
const TEXT_SIZE: f32 = 14.;
const LINE_HEIGHT: f32 = 20.;
const ERROR_LINES: usize = 4;
const TRANSCRIPT_HEIGHT: f32 = 220.;
const FADE_WIDTH: f32 = 24.;
const EXPAND_SIZE: f32 = 24.;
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
    pub fn placeholder(&self, cx: &App) -> LocalizedText {
        crate::i18n::t_resolved(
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
            },
            cx,
        )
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
        self.localized_hint(cx).0
    }

    fn localized_hint(&self, cx: &App) -> (String, &'static str) {
        if let Some(error) = &self.error {
            return localized_error(crate::i18n::current_locale(cx), error);
        }
        let label = |msgid| {
            let label = crate::i18n::t_resolved(msgid, cx);
            (label.text.to_owned(), label.locale)
        };
        match self.phase {
            Phase::Idle | Phase::Starting => label("Starting…"),
            Phase::Transcribing => label("Finishing…"),
            Phase::Recording if self.shortcut.is_empty() => label("Listening…"),
            Phase::Recording if self.hands_free => {
                crate::i18n::tf_resolved("Press {key} to finish", &[("key", &self.shortcut)], cx)
            }
            Phase::Recording => {
                crate::i18n::tf_resolved("Release {key} to finish", &[("key", &self.shortcut)], cx)
            }
        }
    }
}

fn localized_error(locale: &str, error: &str) -> (String, &'static str) {
    let templates = [
        (super::insertion::SCOPED_ACCESS_FAILURE, "pane"),
        (super::insertion::ACCESS_FAILURE, "pane"),
        (super::transcribe::LANGUAGES_UNSUPPORTED, "provider"),
        (super::transcribe::PLATFORM_UNSUPPORTED, "provider"),
    ];
    for (template, key) in templates {
        let placeholder = format!("{{{key}}}");
        let Some((prefix, suffix)) = template.split_once(placeholder.as_str()) else {
            continue;
        };
        if let Some(value) = error
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .filter(|value| !value.is_empty())
        {
            let resolved = crate::i18n::t_resolved_for(locale, template).locale;
            let value = if key == "pane" {
                crate::i18n::t_for(resolved, value)
            } else {
                value.into()
            };
            return crate::i18n::tf_resolved_for(resolved, template, &[(key, &value)]);
        }
    }
    crate::i18n::tf_resolved_for(locale, error, &[])
}

pub fn size(panel: &Panel, cx: &App) -> Size<gpui::Pixels> {
    let transcript = if panel.expanded_view() {
        TRANSCRIPT_HEIGHT
    } else {
        0.
    };
    gpui::size(
        px(BAR_WIDTH + SHADOW_X * 2.),
        px(SHADOW_TOP + transcript + bar_height(error_lines(panel, cx)) + SHADOW_BOTTOM),
    )
}

fn error_lines(panel: &Panel, cx: &App) -> usize {
    if panel.error.is_none() {
        return 1;
    }
    let (error, _) = panel.localized_hint(cx);
    let mut wrapper = cx
        .text_system()
        .line_wrapper(TextStyle::default().font(), px(TEXT_SIZE));
    let lines: usize = error
        .lines()
        .map(|line| {
            let fragments = [LineFragment::text(line)];
            wrapper
                .wrap_line(&fragments, px(text_width()), IndentAdjustment::NoIndent)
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

fn text_width() -> f32 {
    BAR_WIDTH - CANCEL_WIDTH - LEVEL_WIDTH - 2. - TEXT_INSET * 2.
}

pub enum BarEvent {
    Cancel,
    Finish,
    ToggleExpanded,
}

pub struct DictationBar {
    panel: Panel,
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

    fn overflowing(&self, words: &str, window: &Window, font: &Font) -> bool {
        let run = TextRun {
            len: words.len(),
            font: font.clone(),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(words.to_owned()),
            px(TEXT_SIZE),
            &[run],
            None,
        );
        let available = text_width()
            - if self.panel.can_expand() {
                EXPAND_SIZE
            } else {
                0.
            };
        shaped.width > px(available)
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
        let label = crate::i18n::t_resolved(
            if expanded {
                "Collapse transcript"
            } else {
                "Expand transcript"
            },
            cx,
        );
        div()
            .id("dictation-expand")
            .a11y_button(label.text)
            .a11y_language(label.locale)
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
        let mut text_locale = crate::i18n::current_locale(cx);
        let (text, highlight): (SharedString, _) = if !has_words {
            let placeholder = panel.placeholder(cx);
            text_locale = placeholder.locale;
            (placeholder.text.into(), 0..placeholder.text.len())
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
        let bottom_label = crate::i18n::t_resolved("Go to bottom", cx);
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
                    .child(crate::i18n::locale_scope(
                        "dictation-transcript-text",
                        text_locale,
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
                    )),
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
                                .a11y_button(bottom_label.text)
                                .a11y_language(bottom_label.locale)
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
                                .child(bottom_label.text)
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
        (hint, hint_locale): (String, &'static str),
        overflowing: bool,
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
        let cancel_label = crate::i18n::t_resolved(
            if failed {
                "Dismiss"
            } else {
                "Cancel dictation"
            },
            cx,
        );
        let cancel = div()
            .id("dictation-cancel")
            .a11y_button(cancel_label.text)
            .a11y_language(cancel_label.locale)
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
        let center = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .px(px(TEXT_INSET))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .id("dictation-status")
                    .a11y_status_language(hint.clone(), failed, hint_locale)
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
            .when(
                panel.can_expand() && (self.hovered || panel.expanded || !panel.words().is_empty()),
                |view| view.child(self.expand_button(colors, cx)),
            );
        let stop_hovered = self.stop_hovered && recording;
        let live = colors.live;
        let done_label = crate::i18n::t_resolved(
            if transcribing {
                "Finishing dictation"
            } else {
                "Stop dictation"
            },
            cx,
        );
        let trailing = div()
            .id("dictation-done")
            .a11y_button(done_label.text)
            .a11y_disabled_language(!recording, done_label.locale)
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
            .w(px(BAR_WIDTH))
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
        let font = TextStyle::default().font();
        let container = size(&self.panel, cx);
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
            && self.overflowing(&words, window, &font);
        let hint = self.panel.localized_hint(cx);
        let dictation_label = crate::i18n::t_resolved("Dictation", cx);
        let height = bar_height(error_lines(&self.panel, cx));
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
                .a11y_status_language(hint.0.clone(), false, hint.1)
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
                        .w(px(BAR_WIDTH))
                        .h(px(height))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(self.row(hint, overflowing, reduce_motion, &colors, cx)),
                );
            if reduce_motion || self.panel.error.is_some() {
                card.w(px(BAR_WIDTH)).into_any_element()
            } else {
                card.with_animation(
                    "dictation-open",
                    Animation::new(Duration::from_millis(400)).with_easing(back_out),
                    |card, delta| {
                        card.w(px(COLLAPSED_WIDTH + (BAR_WIDTH - COLLAPSED_WIDTH) * delta))
                    },
                )
                .into_any_element()
            }
        };
        crate::i18n::locale_scope(
            "dictation-locale-root",
            crate::i18n::current_locale(cx),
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
    fn hint_follows_the_display_locale_and_tags_english_fallbacks(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::i18n::LocaleState::new("ru"));
            let starting = Panel {
                phase: Phase::Starting,
                ..Panel::default()
            };
            assert_eq!(starting.localized_hint(cx), ("Запускаем…".into(), "ru"));
            let access = super::super::insertion::SCOPED_ACCESS_FAILURE
                .replace("{pane}", "System & App Protection Override");
            let failed = Panel {
                error: Some(access.clone()),
                ..recording()
            };
            assert_eq!(failed.localized_hint(cx), (access, "en"));
        });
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
