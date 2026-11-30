//! The dictation panel: shipping's floating bar in dictation mode (`FloatingBarView.swift` with
//! `DictationTranscript.swift`). It is always dark, its stop control finishes the dictation
//! ("Done"), and the expand control toggles the live transcript preview.

use gpui::{
    Context, EventEmitter, FontWeight, HighlightStyle, Hsla, MouseButton, Render, ScrollHandle,
    SharedString, Size, StyledText, Window, div, prelude::*, px, rgb,
};

use super::controller::Phase;
use crate::meeting::{
    floating::{
        COMPACT_HEIGHT, EXPANDED_PADDING, HANDLE_RESERVED, ICON_SIZE, INSET, STOP_WIDTH,
        container_size, controls_width, hover_handle, icon, palette_with,
    },
    widgets::{dancing_bars, spinner},
};
use crate::platform::windows::{Frame, FrameWindow};
use crate::ui::a11y::Accessible;
use crate::ui::theme::{ACCENT_PRIMARY, radius};

/// Dictation sends `opacity: 1`, which the panel clamps to its maximum.
const OPACITY: f32 = 0.95;

/// What shipping's `getDictationPanelState` hands the panel.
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
}

impl Panel {
    /// The transcript line's placeholder while no words have arrived.
    pub fn placeholder(&self) -> &'static str {
        if self.preview_unavailable {
            // Not an error: the selected model only transcribes once the dictation ends.
            "Your text will appear when you finish."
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
}

/// The panel window's size; the expand control is always shown while dictating.
pub fn size(expanded: bool) -> Size<gpui::Pixels> {
    container_size(expanded, true)
}

/// The panel's next native frame (bottom-left origin, y up): the same bottom edge and horizontal
/// center, scaled from the viewport to the wanted size and kept below the screen's top, so the
/// pill stays where it is while the preview expands above it.
pub fn grow_from_bottom(
    frame: Frame,
    viewport: Size<gpui::Pixels>,
    wanted: Size<gpui::Pixels>,
    visible: Frame,
) -> Frame {
    let scale = |native: f32, from: gpui::Pixels, to: gpui::Pixels| {
        let from = from.as_f32();
        if from > 0. {
            native * to.as_f32() / from
        } else {
            to.as_f32()
        }
    };
    let width = scale(frame.width, viewport.width, wanted.width);
    let height = scale(frame.height, viewport.height, wanted.height);
    let top = visible.y + visible.height;
    Frame {
        x: frame.x + (frame.width - width) / 2.,
        y: frame.y.min(top - height),
        width,
        height,
    }
}

pub enum BarEvent {
    Finish,
    ToggleExpanded,
}

pub struct DictationBar {
    panel: Panel,
    /// The native frame on macOS, resized with the pill's bottom edge fixed.
    native: Option<std::rc::Rc<dyn FrameWindow>>,
    hovered: bool,
    stop_hovered: bool,
    pinned: bool,
    scroll: ScrollHandle,
}

impl EventEmitter<BarEvent> for DictationBar {}

impl DictationBar {
    pub fn new(panel: Panel) -> Self {
        Self {
            panel,
            native: None,
            hovered: false,
            stop_hovered: false,
            pinned: true,
            scroll: ScrollHandle::new(),
        }
    }

    pub fn with_native(mut self, native: Option<Box<dyn FrameWindow>>) -> Self {
        self.native = native.map(std::rc::Rc::from);
        self
    }

    pub fn set(&mut self, panel: Panel, cx: &mut Context<Self>) {
        if panel == self.panel {
            return;
        }
        let words_changed = panel.text != self.panel.text || panel.partial != self.panel.partial;
        if panel.expanded && !self.panel.expanded {
            self.pinned = true;
        }
        self.panel = panel;
        if self.pinned && words_changed {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    fn transcript(&self, color: Hsla, cx: &gpui::App) -> impl IntoElement {
        let panel = &self.panel;
        let (text, highlight): (SharedString, _) =
            if panel.text.is_empty() && panel.partial.is_empty() {
                let placeholder = match panel.placeholder() {
                    "Starting…" => crate::i18n::t("Starting…", cx),
                    "Listening…" => crate::i18n::t("Listening…", cx),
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
        div()
            .w_full()
            .px(px(4.))
            .text_size(px(15.))
            // SwiftUI's 15pt system line plus its 5pt `lineSpacing`.
            .line_height(px(23.))
            .text_color(color)
            .child(StyledText::new(text).with_highlights([(
                highlight,
                // Highlight colors blend over the line's color, so dim with alpha instead.
                HighlightStyle {
                    fade_out: Some(0.4),
                    ..HighlightStyle::default()
                },
            )]))
    }

    fn expanded_panel(
        &self,
        content: Hsla,
        chip: (Hsla, Hsla),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_words = !self.panel.text.is_empty() || !self.panel.partial.is_empty();
        div()
            .size_full()
            .relative()
            .p(px(EXPANDED_PADDING))
            .child(
                div()
                    .id("dictation-transcript")
                    .size_full()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                            .flex()
                            .flex_col()
                            .child(self.transcript(content, cx))
                            .child(div().h(px(EXPANDED_PADDING))),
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
                                .bg(chip.0)
                                .border(px(0.5))
                                .border_color(chip.1)
                                .text_color(content)
                                .text_size(px(11.))
                                .font_weight(crate::ui::theme::MEDIUM)
                                .cursor_pointer()
                                .child(icon("meeting/ArrowDown02Icon.svg", 10., content))
                                .child("Go to bottom")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pinned = true;
                                    this.scroll.scroll_to_bottom();
                                    cx.notify();
                                })),
                        ),
                )
            })
    }
}

impl Render for DictationBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = palette_with(true, OPACITY);
        let expanded = self.panel.expanded;
        let container = size(expanded);
        let viewport = window.viewport_size();
        if viewport != container {
            match self.native.clone() {
                // AppKit's content resize keeps the top edge, which drops the pill when the
                // preview collapses and pushes it off screen when it expands. Grow upward from the
                // pill instead, outside this update (AppKit reports the resize synchronously).
                Some(native) => {
                    if let (Ok(frame), Ok(visible)) = (native.frame(), native.visible_frame()) {
                        let next = grow_from_bottom(frame, viewport, container, visible);
                        if next != frame {
                            cx.spawn(async move |_, _| native.set_frame(next)).detach();
                        }
                    }
                }
                None => window.defer(cx, move |window, _| window.resize(container)),
            }
        }
        let width = container.width - px(INSET * 2.);
        let body = container.height - px(INSET * 2. + HANDLE_RESERVED);
        let handle = self.hovered && !expanded;
        let accent: Hsla = rgb(ACCENT_PRIMARY).into();
        let transcribing = self.panel.phase == Phase::Transcribing;
        let amplitude = if self.panel.phase == Phase::Recording {
            self.panel.amplitude
        } else {
            0.
        };
        let done_label = crate::i18n::t_resolved("Done", cx);
        let dictation_label = crate::i18n::t_resolved("Dictation", cx);
        let stop = div()
            .id("dictation-done")
            .a11y_button(if transcribing {
                "Finishing dictation"
            } else {
                "Stop dictation"
            })
            .a11y_disabled_language(transcribing, crate::i18n::SOURCE_LOCALE)
            .w(px(STOP_WIDTH))
            .h(px(ICON_SIZE))
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .justify_center()
            .bg(if self.stop_hovered {
                accent.opacity(0.18)
            } else {
                palette.control
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.stop_hovered = *hovered;
                cx.notify();
            }))
            .when(!transcribing, |stop| {
                stop.cursor_pointer()
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BarEvent::Finish)))
            })
            .map(|stop| {
                if transcribing {
                    stop.child(spinner("dictation-finishing", 16., palette.content))
                } else if self.stop_hovered {
                    stop.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_color(accent)
                            .child(div().size(px(9.)).rounded(radius::XS).bg(accent))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(done_label.text),
                            ),
                    )
                } else {
                    stop.child(dancing_bars("dictation-bars", amplitude, accent))
                }
            });
        let controls = div()
            .absolute()
            .left((width - px(controls_width(true))) / 2.)
            .top(body - px(COMPACT_HEIGHT))
            .w(px(controls_width(true)))
            .h(px(COMPACT_HEIGHT))
            .flex()
            .items_center()
            .child(stop)
            .child(
                div()
                    .id("dictation-expand")
                    .a11y_button(if expanded { "Collapse" } else { "Expand" })
                    .a11y_language(crate::i18n::SOURCE_LOCALE)
                    .aria_expanded(expanded)
                    .size(px(ICON_SIZE))
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .hover(|style| style.bg(palette.control))
                    .child(icon(
                        if expanded {
                            "meeting/ArrowShrinkIcon.svg"
                        } else {
                            "meeting/ArrowExpandIcon.svg"
                        },
                        14.,
                        palette.content,
                    ))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BarEvent::ToggleExpanded))),
            );
        let bar_height = body + if handle { px(HANDLE_RESERVED) } else { px(0.) };
        let bar_radius = if expanded || handle {
            radius::XL
        } else {
            px(COMPACT_HEIGHT / 2.)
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
                .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
                .child(
                    div()
                        .absolute()
                        .left(px(INSET))
                        .bottom(px(INSET))
                        .w(width)
                        .h(bar_height)
                        .overflow_hidden()
                        .rounded(bar_radius)
                        .bg(if handle {
                            palette.envelope
                        } else {
                            palette.surface
                        })
                        .border(px(0.5))
                        .border_color(palette.outer)
                        .child(
                            div()
                                .absolute()
                                .top(px(1.))
                                .left(px(1.))
                                .right(px(1.))
                                .bottom(px(1.))
                                .rounded(bar_radius - px(1.))
                                .border(px(0.5))
                                .border_color(palette.inner),
                        )
                        .when(handle, |bar| bar.child(hover_handle(palette.dots)))
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .bottom_0()
                                .w(width)
                                .h(body)
                                .when(expanded, |view| {
                                    view.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .left_0()
                                            .w(width)
                                            .h(body - px(COMPACT_HEIGHT))
                                            .child(self.expanded_panel(
                                                palette.content,
                                                (palette.chip, palette.chip_stroke),
                                                cx,
                                            )),
                                    )
                                })
                                .child(controls),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_stays_put_while_the_preview_expands_above_it() {
        let visible = Frame {
            x: 0.,
            y: 0.,
            width: 1440.,
            height: 900.,
        };
        let pill = Frame {
            x: 600.,
            y: 8.,
            width: 200.,
            height: 50.,
        };
        let (compact, expanded) = (size(false), size(true));
        let open = grow_from_bottom(pill, compact, expanded, visible);
        assert_eq!(open.y, pill.y);
        assert_eq!(open.x + open.width / 2., pill.x + pill.width / 2.);
        assert!(open.height > pill.height);
        assert_eq!(grow_from_bottom(open, expanded, compact, visible), pill);
        // Near the top of the screen it moves down only as far as it must.
        let high = Frame { y: 880., ..pill };
        let open = grow_from_bottom(high, compact, expanded, visible);
        assert_eq!(open.y + open.height, 900.);
    }
}
