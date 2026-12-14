//! The floating meeting bar: shipping's macOS panel (`plugins/windows/swift-lib`
//! `FloatingBarView.swift`) with the live transcript bubbles from `meeting-float/route-state.ts`.
//! It renders inside its own transparent window sized by [`container_size`].

use std::{cell::RefCell, rc::Rc, sync::Arc};

use anlg_listener_core::LiveTranscriptSegment;
use anlg_transcript::{ChannelProfile, SegmentKey, SpeakerLabeler};
use desktop_runtime::SessionId;
use gpui::{
    Context, DispatchPhase, Entity, EventEmitter, FontWeight, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Render, ScrollEvent, SharedString, Size, Subscription, Window,
    canvas, div, point, prelude::*, px, rgb, size, svg,
};

use super::live::{CaptureMode, LiveMeeting, LiveState, NoteSpeakers};
use super::widgets::dancing_bars;
use crate::ui::{
    a11y::Accessible,
    scroll::BottomAnchor,
    theme::{radius, theme},
};

pub const INSET: f32 = 4.;
pub const COMPACT_HEIGHT: f32 = 38.;
pub(crate) const STOP_WIDTH: f32 = 62.;
const SOLO_STOP_WIDTH: f32 = 68.;
pub(crate) const ICON_SIZE: f32 = 30.;
const HORIZONTAL_PADDING: f32 = 4.;
const EXPANDED_WIDTH: f32 = 360.;
const EXPANDED_HEIGHT: f32 = 430.;
pub(crate) const EXPANDED_PADDING: f32 = 12.;
const HANDLE_TOP_PADDING: f32 = 7.;
const HANDLE_HEIGHT: f32 = 12.;
pub const HANDLE_RESERVED: f32 = HANDLE_TOP_PADDING + HANDLE_HEIGHT + 2.;
/// Shipping's `LIVE_TRANSCRIPT_PREVIEW_SEGMENT_LIMIT`.
const BUBBLE_LIMIT: usize = 200;
const OVERLAP_MS: i64 = 300;
/// The macOS bar's default `floating_bar_opacity`.
const OPACITY: f32 = 0.78;
/// Shipping's `FloatingBarLayout.dragClickThreshold`: movements past 4px drag the panel and
/// suppress the release click on buttons underneath.
const DRAG_CLICK_THRESHOLD: f32 = 4.;

/// Tracks whole-bar dragging across buttons and content areas (shipping's `dragClickSuppressor`).
#[derive(Default)]
pub(crate) struct FloatingDrag {
    press: Option<DragPress>,
    next_press_id: u64,
    suppress_click: bool,
    #[cfg(test)]
    test_anchor: Option<crate::platform::windows::FloatingDragAnchor>,
    #[cfg(test)]
    moved_origins: Vec<(f64, f64)>,
}

struct DragPress {
    id: u64,
    start: gpui::Point<gpui::Pixels>,
    anchor: Option<crate::platform::windows::FloatingDragAnchor>,
    dragging: bool,
    _poll: Option<gpui::Task<()>>,
}

impl FloatingDrag {
    fn begin(
        drag: &Rc<RefCell<Self>>,
        position: gpui::Point<gpui::Pixels>,
        window: &Window,
        cx: &gpui::App,
    ) {
        let anchor = {
            #[cfg(test)]
            {
                drag.borrow()
                    .test_anchor
                    .or_else(|| crate::platform::windows::floating_drag_anchor(window))
            }
            #[cfg(not(test))]
            {
                crate::platform::windows::floating_drag_anchor(window)
            }
        };
        let threshold_px =
            f64::from(DRAG_CLICK_THRESHOLD) * f64::from(window.scale_factor()).max(1.0);
        let id = {
            let mut this = drag.borrow_mut();
            this.suppress_click = false;
            this.next_press_id = this.next_press_id.wrapping_add(1);
            let id = this.next_press_id;
            this.press = Some(DragPress {
                id,
                start: position,
                anchor,
                dragging: false,
                _poll: None,
            });
            id
        };
        if anchor.is_some() {
            let weak = Rc::downgrade(drag);
            let poll = crate::platform::windows::start_floating_drag_poll(window, cx, move |ptr| {
                let Some(drag) = weak.upgrade() else {
                    return crate::platform::windows::FloatingDragPoll::Stop;
                };
                drag.borrow_mut().poll_pointer(id, ptr, threshold_px)
            });
            if let Some(press) = drag.borrow_mut().press.as_mut()
                && press.id == id
            {
                press._poll = poll;
            }
        }
    }

    fn poll_pointer(
        &mut self,
        press_id: u64,
        pointer: Option<(f64, f64)>,
        threshold_px: f64,
    ) -> crate::platform::windows::FloatingDragPoll {
        let Some(press) = self.press.as_mut() else {
            return crate::platform::windows::FloatingDragPoll::Stop;
        };
        if press.id != press_id {
            return crate::platform::windows::FloatingDragPoll::Stop;
        }
        let Some((pointer_x, pointer_y)) = pointer else {
            self.finish();
            return crate::platform::windows::FloatingDragPoll::Stop;
        };
        let Some(anchor) = press.anchor else {
            return crate::platform::windows::FloatingDragPoll::Stop;
        };
        if !press.dragging {
            let (start_x, start_y) = anchor.pointer();
            if (pointer_x - start_x).hypot(pointer_y - start_y) < threshold_px {
                return crate::platform::windows::FloatingDragPoll::Wait;
            }
            press.dragging = true;
            self.suppress_click = true;
        }
        let (x, y) = anchor.next_origin(pointer_x, pointer_y);
        #[cfg(test)]
        self.moved_origins.push((x, y));
        crate::platform::windows::FloatingDragPoll::Move(x.round() as i32, y.round() as i32)
    }

    fn update(&mut self, event: &MouseMoveEvent, window: &Window, cx: &gpui::App) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish();
            return;
        }
        let Some(press) = self.press.as_mut() else {
            return;
        };
        let was_dragging = press.dragging;
        if !was_dragging {
            let dx = f32::from(event.position.x - press.start.x);
            let dy = f32::from(event.position.y - press.start.y);
            if dx.hypot(dy) < DRAG_CLICK_THRESHOLD {
                return;
            }
            press.dragging = true;
            self.suppress_click = true;
        }
        if let Some(anchor) = press.anchor {
            #[cfg(test)]
            if self.test_anchor.is_some() {
                let (start_x, start_y) = anchor.pointer();
                let dx = f64::from(f32::from(event.position.x - press.start.x));
                let dy = f64::from(f32::from(event.position.y - press.start.y));
                self.moved_origins
                    .push(anchor.next_origin(start_x + dx, start_y + dy));
                return;
            }
            if !crate::platform::windows::move_floating_panel(window, anchor, cx) && !was_dragging {
                #[cfg(not(test))]
                crate::platform::windows::start_window_move(window);
            }
        } else if !was_dragging {
            #[cfg(not(test))]
            crate::platform::windows::start_window_move(window);
        }
    }

    fn finish(&mut self) {
        if let Some(press) = self.press.take()
            && press.dragging
        {
            self.suppress_click = true;
        }
    }

    fn clear_suppressed_click(&mut self) {
        self.suppress_click = false;
    }

    pub(crate) fn suppressing_click(&self) -> bool {
        self.suppress_click
    }
}

/// Registers window-wide capture/bubble mouse listeners so dragging anywhere on a floating bar
/// (including over buttons and the expanded transcript) moves the panel without triggering clicks.
/// Must be mounted as the first child of the bar's root so its `Bubble` mouse-up runs after child
/// `on_click` handlers and clears click suppression cleanly.
pub(crate) fn floating_drag_canvas(drag: Rc<RefCell<FloatingDrag>>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let down = drag.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    FloatingDrag::begin(&down, event.position, window, cx);
                }
            });
            let moved = drag.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    moved.borrow_mut().update(event, window, cx);
                }
            });
            let up = drag.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
                if event.button != MouseButton::Left {
                    return;
                }
                match phase {
                    DispatchPhase::Capture => up.borrow_mut().finish(),
                    DispatchPhase::Bubble => up.borrow_mut().clear_suppressed_click(),
                }
            });
        },
    )
    .absolute()
    .size_0()
}

pub enum FloatingEvent {
    Stop,
}

pub(crate) fn controls_width(shows_expand: bool) -> f32 {
    if shows_expand {
        STOP_WIDTH + ICON_SIZE
    } else {
        SOLO_STOP_WIDTH
    }
}

/// The panel's window size, the bar plus its inset and hover-handle reserve.
pub fn container_size(expanded: bool, shows_expand: bool) -> Size<gpui::Pixels> {
    let (width, height) = if expanded {
        (EXPANDED_WIDTH, EXPANDED_HEIGHT)
    } else {
        (
            controls_width(shows_expand) + HORIZONTAL_PADDING * 2.,
            COMPACT_HEIGHT,
        )
    };
    size(
        px(width + INSET * 2.),
        px(height + HANDLE_RESERVED + INSET * 2.),
    )
}

/// Shipping's `getFloatingLiveCaptionToggleVisible`: captions exist only for live transcription.
pub fn shows_expand(live: &LiveMeeting) -> bool {
    live.capture == CaptureMode::Live || live.paused.is_some()
}

/// Whether the transcript drawer can show now. A locked app keeps the bar's controls but not the
/// transcript, and unlocking restores the drawer as it was.
pub fn transcript_allowed(live: &LiveMeeting, cx: &gpui::App) -> bool {
    shows_expand(live) && !crate::application::lock::is_gated(cx)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bubble {
    pub id: String,
    pub speaker: SharedString,
    pub text: SharedString,
    pub is_self: bool,
    start_ms: i64,
    end_ms: i64,
    pub overlaps_previous: bool,
    pub overlaps_next: bool,
}

/// Shipping's `getFloatingSegmentText`.
fn segment_text(segment: &LiveTranscriptSegment) -> String {
    let words: Vec<&str> = segment
        .words
        .iter()
        .map(|word| word.text.trim())
        .filter(|word| !word.is_empty())
        .collect();
    let mut joined = String::new();
    for word in words {
        let punctuation = word.starts_with([',', '.', '?', '!', ';', ':']);
        if !joined.is_empty() && !punctuation {
            joined.push(' ');
        }
        joined.push_str(word);
    }
    let text = if joined.is_empty() {
        segment.text.as_str()
    } else {
        joined.as_str()
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Shipping's `getFloatingTranscriptBubbles`: the newest segments as chat bubbles, the
/// microphone as "You" and other voices numbered in the order they were first heard.
pub fn bubbles(
    segments: &[Arc<LiveTranscriptSegment>],
    labeler: &mut SpeakerLabeler,
) -> Vec<Bubble> {
    bubbles_for_locale(segments, labeler, crate::i18n::SOURCE_LOCALE, None)
}

/// [`bubbles`] in `locale`, naming voices as the recording note does when `speakers` is known.
pub fn bubbles_for_locale(
    segments: &[Arc<LiveTranscriptSegment>],
    labeler: &mut SpeakerLabeler,
    locale: &str,
    speakers: Option<&NoteSpeakers>,
) -> Vec<Bubble> {
    let start = segments.len().saturating_sub(BUBBLE_LIMIT);
    let self_label = super::speaker::self_display_label_for(
        locale,
        speakers.and_then(|speakers| speakers.self_name.as_deref()),
    );
    let speaker_context = speakers.map(|speakers| anlg_transcript::SpeakerContext {
        intervals: speakers.speaker_intervals.clone(),
        meetings: Vec::new(),
    });
    let live_started_at = speakers.map_or(0, |speakers| speakers.live_started_at);
    let mut bubbles: Vec<Bubble> = segments[start..]
        .iter()
        .filter_map(|segment| {
            let text = segment_text(segment);
            if text.is_empty() {
                return None;
            }
            // Every voice takes a number in first-heard order, the microphone included, so
            // remote voices keep the transcript tab's numbers.
            let number = labeler.unknown_speaker_number(&anonymous(&segment.key));
            // The note's own verdict on a stored word wins; only words it has not stored yet fall
            // back to the microphone evidence of their moment.
            let owner_at = |start_ms: i64, end_ms: i64| {
                speaker_context.as_ref().is_none_or(|context| {
                    context.owner_microphone_at(
                        live_started_at.saturating_add(start_ms),
                        live_started_at.saturating_add(end_ms),
                    )
                })
            };
            let microphone_self = segment.key.channel == ChannelProfile::DirectMic
                && if segment.words.is_empty() {
                    owner_at(segment.start_ms, segment.end_ms)
                } else {
                    segment.words.iter().all(|word| {
                        word.id
                            .as_deref()
                            .and_then(|id| speakers?.microphone_owner.get(id).copied())
                            .unwrap_or_else(|| owner_at(word.start_ms, word.end_ms))
                    })
                };
            // A bubble takes a hand-assigned name only when the note gives it to all of its
            // words, a partial word following the word before it; a bubble the note splits
            // between speakers names no one.
            let assigned: Vec<Option<&(SharedString, bool)>> = speakers
                .map(|speakers| {
                    let mut previous = None;
                    segment
                        .words
                        .iter()
                        .map(|word| {
                            previous = match word.id.as_deref() {
                                Some(id) => speakers.assigned.get(id),
                                None => previous,
                            };
                            previous
                        })
                        .collect()
                })
                .unwrap_or_default();
            let shared = assigned
                .first()
                .copied()
                .flatten()
                .filter(|first| assigned.iter().all(|label| *label == Some(*first)));
            let split = shared.is_none() && assigned.iter().any(Option::is_some);
            let remote = speakers.and_then(|speakers| speakers.remote.as_ref());
            let (speaker, is_self) = if let Some((label, assigned_self)) = shared {
                if *assigned_self {
                    (self_label.clone(), true)
                } else {
                    (label.to_string(), false)
                }
            } else if split {
                (format!("Speaker {number}"), false)
            } else if microphone_self {
                (self_label.clone(), true)
            } else if segment.key.channel == ChannelProfile::RemoteParty
                && segment.key.speaker_human_id.is_none()
                && let Some(remote) = remote
            {
                (remote.to_string(), false)
            } else {
                (format!("Speaker {number}"), false)
            };
            Some(Bubble {
                id: segment.id.clone(),
                speaker: speaker.into(),
                text: text.into(),
                is_self,
                start_ms: segment.start_ms,
                end_ms: segment.end_ms,
                overlaps_previous: false,
                overlaps_next: false,
            })
        })
        .collect();
    mark_overlaps(&mut bubbles);
    bubbles
}

fn anonymous(key: &SegmentKey) -> SegmentKey {
    SegmentKey {
        speaker_human_id: None,
        ..key.clone()
    }
}

/// Shipping's `markFloatingTranscriptOverlaps`: speech that runs 300ms into another speaker's.
fn mark_overlaps(bubbles: &mut [Bubble]) {
    fn other(boundaries: &[(bool, SharedString, i64)], bubble: &Bubble) -> Option<i64> {
        boundaries
            .iter()
            .find(|(is_self, speaker, _)| *is_self != bubble.is_self || *speaker != bubble.speaker)
            .map(|boundary| boundary.2)
    }
    fn rank(
        boundaries: &mut Vec<(bool, SharedString, i64)>,
        bubble: &Bubble,
        value: i64,
        largest: bool,
    ) {
        let better = |candidate: i64, current: i64| {
            if largest {
                candidate > current
            } else {
                candidate < current
            }
        };
        match boundaries
            .iter_mut()
            .find(|(is_self, speaker, _)| *is_self == bubble.is_self && *speaker == bubble.speaker)
        {
            Some(existing) if better(value, existing.2) => existing.2 = value,
            Some(_) => {}
            None => boundaries.push((bubble.is_self, bubble.speaker.clone(), value)),
        }
        boundaries.sort_by_key(|boundary| if largest { -boundary.2 } else { boundary.2 });
        boundaries.truncate(2);
    }
    let mut latest_ends = Vec::new();
    for bubble in bubbles.iter_mut() {
        let long = bubble.end_ms - bubble.start_ms >= OVERLAP_MS;
        bubble.overlaps_previous = long
            && other(&latest_ends, bubble).is_some_and(|end| end >= bubble.start_ms + OVERLAP_MS);
        rank(&mut latest_ends, bubble, bubble.end_ms, true);
    }
    let mut earliest_starts = Vec::new();
    for bubble in bubbles.iter_mut().rev() {
        bubble.overlaps_next = other(&earliest_starts, bubble)
            .is_some_and(|start| start <= bubble.end_ms - OVERLAP_MS);
        if bubble.end_ms - bubble.start_ms >= OVERLAP_MS {
            rank(&mut earliest_starts, bubble, bubble.start_ms, false);
        }
    }
}

pub struct FloatingBar {
    live: Entity<LiveState>,
    session: Option<SessionId>,
    expanded: bool,
    hovered: bool,
    stop_hovered: bool,
    labeler: SpeakerLabeler,
    bubbles: Vec<Bubble>,
    segments: Option<Arc<[Arc<LiveTranscriptSegment>]>>,
    speakers: Option<Arc<NoteSpeakers>>,
    locale: &'static str,
    scroll: BottomAnchor,
    drag: Rc<RefCell<FloatingDrag>>,
    _observe: Subscription,
    _locale_observe: Subscription,
}

impl EventEmitter<FloatingEvent> for FloatingBar {}

impl FloatingBar {
    pub fn new(live: Entity<LiveState>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&live, |this, _, cx| this.refresh(cx));
        let locale_observe =
            cx.observe_global::<crate::i18n::LocaleState>(|this, cx| this.refresh(cx));
        let mut bar = Self {
            live,
            session: None,
            expanded: false,
            hovered: false,
            stop_hovered: false,
            labeler: SpeakerLabeler::new(),
            bubbles: Vec::new(),
            segments: None,
            speakers: None,
            locale: crate::i18n::current_locale(cx),
            scroll: BottomAnchor::new(true),
            drag: Rc::new(RefCell::new(FloatingDrag::default())),
            _observe: observe,
            _locale_observe: locale_observe,
        };
        bar.refresh(cx);
        bar
    }

    /// Whether the live transcript drawer is currently expanded.
    pub fn expanded(&self) -> bool {
        self.expanded
    }

    /// Opens or collapses the live transcript, as the expand control does.
    pub fn set_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        let shows_expand = self.live.read(cx).current().is_some_and(shows_expand);
        let expanded = expanded && shows_expand;
        if self.expanded != expanded {
            self.expanded = expanded;
            self.scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(live) = self.live.read(cx).current().cloned() else {
            return;
        };
        if self.session.as_ref() != Some(&live.session) {
            // Each meeting starts with captions minimized (`LiveCaptionDefaultVisibilitySync`).
            self.session = Some(live.session.clone());
            self.labeler = SpeakerLabeler::new();
            self.expanded = false;
            self.scroll.pin();
        }
        if self.expanded && !shows_expand(&live) {
            self.set_expanded(false, cx);
        }
        let locale = crate::i18n::current_locale(cx);
        let speakers = self.live.read(cx).note_speakers(&live.session).cloned();
        let changed = self
            .segments
            .as_ref()
            .is_none_or(|segments| !Arc::ptr_eq(segments, &live.segments))
            || self.locale != locale
            || self.speakers.as_ref().map(Arc::as_ptr) != speakers.as_ref().map(Arc::as_ptr);
        if changed {
            self.bubbles = bubbles_for_locale(
                &live.segments,
                &mut self.labeler,
                locale,
                speakers.as_deref(),
            );
            self.segments = Some(live.segments.clone());
            self.speakers = speakers;
            self.locale = locale;
        }
        cx.notify();
    }

    fn expanded_panel(
        &self,
        palette: &Palette,
        notice: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut previous: Option<&Bubble> = None;
        let mut rows = Vec::new();
        for bubble in &self.bubbles {
            let label = previous.is_none_or(|previous| {
                previous.speaker != bubble.speaker || previous.is_self != bubble.is_self
            });
            rows.push(bubble_row(bubble, label, palette).into_any_element());
            previous = Some(bubble);
        }
        self.scroll.sync_render(true);
        let has_content = !self.bubbles.is_empty();
        div()
            .size_full()
            .relative()
            .p(px(EXPANDED_PADDING))
            .child(
                div()
                    .id("floating-transcript")
                    .debug_selector(|| "floating-transcript".into())
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(self.scroll.handle())
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                        if this.scroll.on_scroll(event, window) {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .children(rows)
                            .when_some(notice, |view, notice| {
                                view.child(
                                    div()
                                        .w_full()
                                        .py(px(6.))
                                        .text_size(px(12.))
                                        .text_center()
                                        .text_color(palette.content.opacity(0.55))
                                        .child(notice),
                                )
                            })
                            .child(div().h(px(EXPANDED_PADDING)))
                            .child(
                                div()
                                    .id("floating-transcript-anchor")
                                    .h(px(1.))
                                    .flex_shrink_0(),
                            ),
                    ),
            )
            .when(
                !self.scroll.is_pinned() && !self.scroll.is_at_bottom() && has_content,
                |view| {
                    let bottom = crate::i18n::t_resolved("Go to bottom", cx);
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
                                    .id("floating-bottom")
                                    .a11y_button(bottom.text)
                                    .a11y_language(bottom.locale)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(12.))
                                    .py(px(7.))
                                    .rounded(radius::FULL)
                                    .bg(palette.chip)
                                    .border(px(0.5))
                                    .border_color(palette.chip_stroke)
                                    .text_color(palette.content)
                                    .text_size(px(11.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .cursor_pointer()
                                    .child(icon(
                                        "meeting/ArrowDown02Icon.svg",
                                        10.,
                                        palette.content,
                                    ))
                                    .child(bottom.text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.drag.borrow().suppressing_click() {
                                            return;
                                        }
                                        this.scroll.scroll_to_bottom();
                                        cx.notify();
                                    })),
                            ),
                    )
                },
            )
    }
}

pub(crate) struct Palette {
    pub content: Hsla,
    pub surface: Hsla,
    pub envelope: Hsla,
    pub control: Hsla,
    pub outer: Hsla,
    pub inner: Hsla,
    pub dots: Hsla,
    pub chip: Hsla,
    pub chip_stroke: Hsla,
    bubble_speaker: Hsla,
    bubble_overlap_icon: Hsla,
    bubble_text: Hsla,
    bubble_self: Hsla,
    bubble_other: Hsla,
    overlap: Hsla,
}

fn palette(dark: bool) -> Palette {
    palette_with(dark, OPACITY)
}

/// The bar's colors at a `floating_bar_opacity`; dictation draws at its 0.95 maximum.
pub(crate) fn palette_with(dark: bool, opacity: f32) -> Palette {
    let content: Hsla = if dark { rgb(0xffffff) } else { rgb(0x1f1c1a) }.into();
    let surface: Hsla = if dark { rgb(0x6e7066) } else { rgb(0xdbd9d1) }.into();
    let pick = |dark_value: f32, light_value: f32| if dark { dark_value } else { light_value };
    Palette {
        content,
        surface: surface.opacity(opacity * 0.82),
        envelope: surface.opacity((opacity * 1.08).min(0.95)),
        control: content.opacity(pick(0.10, 0.07)),
        outer: content.opacity(pick(0.14, 0.12)),
        inner: content.opacity(pick(0.28, 0.18)),
        dots: content.opacity(pick(0.48, 0.36)),
        chip: if dark { rgb(0x2e2e2b) } else { rgb(0xf2f2ed) }.into(),
        chip_stroke: if dark { rgb(0x5c5c57) } else { rgb(0xc2bfb8) }.into(),
        bubble_speaker: content.opacity(pick(0.88, 0.78)),
        bubble_overlap_icon: content.opacity(pick(0.72, 0.62)),
        bubble_text: content,
        bubble_self: if dark {
            gpui::black().opacity(0.36)
        } else {
            gpui::white().opacity(0.62)
        },
        bubble_other: if dark {
            gpui::black().opacity(0.24)
        } else {
            gpui::white().opacity(0.40)
        },
        overlap: content.opacity(pick(0.26, 0.24)),
    }
}

pub(crate) const ACCENT: u32 = 0xff334d;
const ERROR_ACCENT: u32 = 0xff403d;

pub(crate) fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

fn bubble_row(bubble: &Bubble, label: bool, palette: &Palette) -> impl IntoElement {
    let overlapping = bubble.overlaps_previous || bubble.overlaps_next;
    let content = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .when(label || overlapping, |view| {
            view.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .when(label, |row| {
                        row.child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.bubble_speaker)
                                .truncate()
                                .child(bubble.speaker.clone()),
                        )
                    })
                    .when(overlapping, |row| {
                        row.child(
                            div()
                                .size(px(12.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(8.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.bubble_overlap_icon)
                                .child("↔"),
                        )
                    }),
            )
        })
        .child(
            div()
                .w_full()
                .px(px(11.))
                .py(px(8.))
                .rounded(radius::LG)
                .bg(if bubble.is_self {
                    palette.bubble_self
                } else {
                    palette.bubble_other
                })
                .when(overlapping, |view| {
                    view.border_1().border_color(palette.overlap)
                })
                .text_size(px(13.))
                .line_height(px(17.))
                .text_color(palette.bubble_text)
                .child(bubble.text.clone()),
        );
    div()
        .flex()
        .w_full()
        .when(bubble.is_self, |row| {
            row.child(div().w(px(40.)).flex_shrink_0())
        })
        .child(content)
        .when(!bubble.is_self, |row| {
            row.child(div().w(px(40.)).flex_shrink_0())
        })
}

pub(crate) fn hover_handle(color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            const DOT: f32 = 1.6;
            let mut y = DOT / 2.;
            while y <= HANDLE_HEIGHT {
                let mut x = DOT / 2.;
                while px(x) <= bounds.size.width {
                    window.paint_quad(radius::pill_fill(
                        gpui::Bounds::new(
                            point(
                                bounds.left() + px(x - DOT / 2.),
                                bounds.top() + px(y - DOT / 2.),
                            ),
                            size(px(DOT), px(DOT)),
                        ),
                        color,
                    ));
                    x += 5.;
                }
                y += 7.;
            }
        },
    )
    .absolute()
    .top(px(HANDLE_TOP_PADDING))
    .left(px(8.))
    .right(px(8.))
    .h(px(HANDLE_HEIGHT))
}

impl Render for FloatingBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_locale = crate::i18n::current_locale(cx);
        let Some(live) = self.live.read(cx).current().cloned() else {
            crate::platform::windows::sync_floating_glass_backdrop(
                window,
                None,
                crate::zoom::factor(cx),
            );
            return crate::i18n::locale_scope(
                "floating-bar-locale-root",
                active_locale,
                div().id("floating-bar").size_full(),
            );
        };
        let dark = theme(window).background.l < 0.5;
        let palette = palette(dark);
        let shows_expand = transcript_allowed(&live, cx);
        let expanded = self.expanded && shows_expand;
        let container = container_size(expanded, shows_expand);
        // The bar owns its window's size: compact, or tall enough for the live transcript.
        if window.viewport_size() != container {
            window.defer(cx, move |window, _| window.resize(container));
        }
        let width = container.width - px(INSET * 2.);
        let body = container.height - px(INSET * 2. + HANDLE_RESERVED);
        let handle = self.hovered && !expanded;
        let error = live.warning.is_some();
        // A recording without transcription keeps the alert mark until it stops.
        let setup_required = matches!(live.capture, CaptureMode::SetupRequired(_));
        let alert = error || setup_required;
        let accent: Hsla = rgb(if error { ERROR_ACCENT } else { ACCENT }).into();
        let notice = live.warning.clone().or_else(|| live.paused.clone());
        let stop_width = if shows_expand {
            STOP_WIDTH
        } else {
            SOLO_STOP_WIDTH
        };
        let stop_listening = crate::i18n::t_resolved("Stop listening", cx);
        let stop_text = crate::i18n::t("Stop", cx);
        let stop = div()
            .id("floating-stop")
            .debug_selector(|| "floating-stop".into())
            .a11y_button(stop_listening.text)
            .a11y_language(stop_listening.locale)
            .when(setup_required, |stop| {
                stop.aria_description(crate::i18n::t("Recording without a transcript", cx))
            })
            .w(px(stop_width))
            .h(px(ICON_SIZE))
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .justify_center()
            .bg(if self.stop_hovered {
                Hsla::from(rgb(ACCENT)).opacity(0.18)
            } else {
                palette.control
            })
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.stop_hovered = *hovered;
                cx.notify();
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.drag.borrow().suppressing_click() {
                    return;
                }
                cx.emit(FloatingEvent::Stop);
            }))
            .map(|stop| {
                if self.stop_hovered {
                    stop.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_color(rgb(ACCENT))
                            .child(div().size(px(9.)).rounded(radius::XS).bg(rgb(ACCENT)))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(stop_text),
                            ),
                    )
                } else if alert {
                    stop.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(1.5))
                            .child(div().w(px(3.2)).h(px(8.)).rounded(radius::FULL).bg(accent))
                            .child(div().size(px(3.2)).rounded(radius::FULL).bg(accent)),
                    )
                } else {
                    stop.child(dancing_bars("floating-bars", live.amplitude, accent))
                }
            });
        let controls = div()
            .absolute()
            .left((width - px(controls_width(shows_expand))) / 2.)
            .top(body - px(COMPACT_HEIGHT))
            .w(px(controls_width(shows_expand)))
            .h(px(COMPACT_HEIGHT))
            .flex()
            .items_center()
            .child(stop)
            .when(shows_expand, |controls| {
                controls.child(
                    div()
                        .id("floating-expand")
                        .debug_selector(|| "floating-expand".into())
                        .a11y_button(if expanded { "Collapse" } else { "Expand" })
                        .a11y_language(crate::i18n::SOURCE_LOCALE)
                        .aria_expanded(expanded)
                        .size(px(ICON_SIZE))
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.drag.borrow().suppressing_click() {
                                return;
                            }
                            this.set_expanded(!expanded, cx);
                        })),
                )
            });
        let bar_height = body + if handle { px(HANDLE_RESERVED) } else { px(0.) };
        let bar_radius = if expanded || handle {
            radius::XL
        } else {
            px(COMPACT_HEIGHT / 2.)
        };
        let native_glass = crate::platform::windows::sync_floating_glass_backdrop(
            window,
            Some(crate::platform::windows::FloatingGlassBackdrop {
                x: INSET,
                y: INSET,
                width: f32::from(width),
                height: f32::from(bar_height),
                corner_radius: f32::from(bar_radius),
                dark,
                tinted: false,
                interactive: !expanded,
            }),
            crate::zoom::factor(cx),
        );
        let meeting_label = crate::i18n::t_resolved("Meeting", cx);
        crate::i18n::locale_scope(
            "floating-bar-locale-root",
            active_locale,
            div()
                .id("floating-bar")
                .a11y_group(gpui::Role::Toolbar, meeting_label.text)
                .a11y_language(meeting_label.locale)
                .size_full()
                .relative()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.hovered = *hovered;
                    cx.notify();
                }))
                .child(floating_drag_canvas(self.drag.clone()))
                .child(
                    div()
                        .absolute()
                        .left(px(INSET))
                        .bottom(px(INSET))
                        .w(width)
                        .h(bar_height)
                        .overflow_hidden()
                        .rounded(bar_radius)
                        .when(!native_glass, |bar| {
                            bar.bg(if handle {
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
                        })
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
                                            .child(self.expanded_panel(&palette, notice, cx)),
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
    use anlg_transcript::SegmentWord;

    fn segment(
        id: &str,
        channel: ChannelProfile,
        speaker: Option<i32>,
        range: (i64, i64),
        words: &[&str],
    ) -> Arc<LiveTranscriptSegment> {
        Arc::new(LiveTranscriptSegment {
            id: id.into(),
            key: SegmentKey {
                channel,
                speaker_index: speaker,
                speaker_human_id: None,
            },
            start_ms: range.0,
            end_ms: range.1,
            text: String::new(),
            words: words
                .iter()
                .map(|text| SegmentWord {
                    text: (*text).into(),
                    start_ms: range.0,
                    end_ms: range.1,
                    channel,
                    is_final: true,
                    id: None,
                })
                .collect(),
        })
    }

    #[test]
    fn bubbles_label_speakers_join_words_and_mark_overlapping_speech() {
        let segments = [
            segment(
                "a",
                ChannelProfile::DirectMic,
                None,
                (0, 2000),
                &[" Hello", " there", " ."],
            ),
            segment(
                "b",
                ChannelProfile::RemoteParty,
                Some(1),
                (1500, 4000),
                &[" Hi"],
            ),
            segment(
                "c",
                ChannelProfile::RemoteParty,
                Some(0),
                (4200, 5000),
                &[" Yes", ","],
            ),
            segment(
                "d",
                ChannelProfile::RemoteParty,
                Some(1),
                (5000, 5100),
                &["  "],
            ),
        ];
        let mut labeler = SpeakerLabeler::new();
        let bubbles = bubbles(&segments, &mut labeler);
        let summary: Vec<_> = bubbles
            .iter()
            .map(|bubble| {
                (
                    bubble.speaker.as_ref(),
                    bubble.text.as_ref(),
                    bubble.is_self,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("You", "Hello there.", true),
                ("Speaker 2", "Hi", false),
                ("Speaker 3", "Yes,", false)
            ]
        );
        assert!(bubbles[0].overlaps_next && bubbles[1].overlaps_previous);
        assert!(!bubbles[2].overlaps_previous && !bubbles[2].overlaps_next);
        // Numbering is first-heard for the meeting, so later windows keep each voice's number.
        let later = super::bubbles(&segments[2..3], &mut labeler);
        assert_eq!(later[0].speaker.as_ref(), "Speaker 3");
    }

    #[gpui::test]
    fn live_captions_name_voices_as_the_recording_note_does(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |sql: &'static str| {
            let reply = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })
                })
                .unwrap();
            futures::executor::block_on(reply.receive()).unwrap();
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Weekly sync')");
        sql("INSERT INTO humans (id, name) VALUES ('h-ana', 'Ana Lima'), ('h-ben', 'Ben Ortiz')");
        sql(
            "INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-ana', 's', 'h-ana', 'auto')",
        );
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, speaker_hints_json)
            VALUES ('t', 's', 0, 4000,
              '[{"id":"wa","text":"Hello","start_ms":0,"end_ms":900,"channel":0},{"id":"wb","text":"Hi","start_ms":1000,"end_ms":1900,"channel":1},{"id":"we1","text":"Then","start_ms":4000,"end_ms":4400,"channel":1},{"id":"we2","text":"me","start_ms":4500,"end_ms":4900,"channel":1},{"id":"wf","text":"yes","start_ms":5500,"end_ms":5900,"channel":1}]',
              '[{"id":"wb:user_speaker_assignment:segment","word_id":"wb","type":"user_speaker_assignment","value":"{\"human_id\":\"h-ben\",\"scope\":\"segment\",\"word_ids\":[\"wb\"]}"},{"id":"we2:user_speaker_assignment:segment","word_id":"we2","type":"user_speaker_assignment","value":"{\"human_id\":\"h-ben\",\"scope\":\"segment\",\"word_ids\":[\"we2\"]}"},{"id":"wf:user_speaker_assignment:segment","word_id":"wf","type":"user_speaker_assignment","value":"{\"human_id\":\"h-ben\",\"scope\":\"segment\",\"word_ids\":[\"wf\"]}"}]')"#,
        );
        let follow = runtime.clone();
        let (bar, cx) = cx.add_window_view(|_, cx| {
            let session = SessionId("s".into());
            let live = LiveState::install(cx);
            let mut meeting =
                LiveMeeting::new(session.clone(), super::super::live::SessionMode::Active);
            let mut assigned = segment(
                "b",
                ChannelProfile::RemoteParty,
                Some(0),
                (1000, 1900),
                &["Hi"],
            );
            Arc::get_mut(&mut assigned).unwrap().words[0].id = Some("wb".into());
            let mut split = segment(
                "e",
                ChannelProfile::RemoteParty,
                Some(0),
                (4000, 4900),
                &["Then", "me"],
            );
            let words = &mut Arc::get_mut(&mut split).unwrap().words;
            words[0].id = Some("we1".into());
            words[1].id = Some("we2".into());
            let mut leading_partial = segment(
                "f",
                ChannelProfile::RemoteParty,
                Some(0),
                (5000, 5900),
                &["So", "yes"],
            );
            Arc::get_mut(&mut leading_partial).unwrap().words[1].id = Some("wf".into());
            let mut microphone =
                segment("a", ChannelProfile::DirectMic, None, (0, 900), &["Hello"]);
            Arc::get_mut(&mut microphone).unwrap().words[0].id = Some("wa".into());
            meeting.segments = Arc::from([
                microphone,
                assigned,
                segment(
                    "c",
                    ChannelProfile::MixedCapture,
                    None,
                    (2000, 2900),
                    &["Room"],
                ),
                segment(
                    "d",
                    ChannelProfile::RemoteParty,
                    Some(1),
                    (3000, 3900),
                    &["Later"],
                ),
                split,
                leading_partial,
            ]);
            live.update(cx, |state, cx| {
                state.set(Some(meeting), cx);
                state.follow_note_speakers(&follow, Some(session), cx);
            });
            FloatingBar::new(live, cx)
        });
        let settle = |cx: &mut gpui::VisualTestContext, expected: [&str; 6]| {
            for _ in 0..400 {
                cx.run_until_parked();
                let speakers = bar.read_with(cx, |bar, _| {
                    bar.bubbles
                        .iter()
                        .map(|bubble| bubble.speaker.to_string())
                        .collect::<Vec<_>>()
                });
                if speakers == expected {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("captions never showed {expected:?}");
        };

        settle(
            cx,
            [
                "You",
                "Ben Ortiz",
                "Speaker 3",
                "Ana Lima",
                "Speaker 2",
                "Speaker 2",
            ],
        );

        sql(
            "INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-ben', 's', 'h-ben', 'manual')",
        );
        settle(
            cx,
            [
                "You",
                "Ben Ortiz",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );

        // Marked "This is me", the microphone and the bubble assigned to them read as the user.
        sql(r#"INSERT INTO app_settings (id, value_json) VALUES ('self_human_id', '"h-ben"')"#);
        settle(
            cx,
            [
                "Ben Ortiz (you)",
                "Ben Ortiz (you)",
                "Speaker 3",
                "Ana Lima",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        let selves = |cx: &mut gpui::VisualTestContext| {
            bar.read_with(cx, |bar, _| {
                bar.bubbles
                    .iter()
                    .map(|bubble| bubble.is_self)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(selves(cx), [true, true, false, false, false, false]);

        // The microphone is the user's only while the recording's own interval says so: a room
        // microphone shared with others is not, whichever comes first.
        sql(
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":1000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]},{"start_ms":1000,"end_ms":7000,"active_call":false,"calendar_call":false,"mic_isolated":true,"shared_microphone":false,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        settle(
            cx,
            [
                "Speaker 1",
                "Ben Ortiz (you)",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [false, true, false, false, false, false]);
        sql(
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":1000,"active_call":false,"calendar_call":false,"mic_isolated":true,"shared_microphone":false,"title":"","self_names":[],"participants":[]},{"start_ms":1000,"end_ms":7000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        settle(
            cx,
            [
                "Ben Ortiz (you)",
                "Ben Ortiz (you)",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [true, true, false, false, false, false]);
        sql("UPDATE sessions SET metadata_json = '{}' WHERE id = 's'");
        sql("DELETE FROM app_settings WHERE id = 'self_human_id'");

        sql(
            "UPDATE transcripts SET speaker_hints_json = '[]', content_revision = content_revision + 1 WHERE id = 't'",
        );
        settle(
            cx,
            [
                "You",
                "Speaker 2",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );

        // On a call the note names only the microphone's dominant voice; a guest the saved
        // transcript leaves anonymous is not the user while it is captioned either.
        sql(
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":10000,"active_call":true,"calendar_call":false,"mic_isolated":false,"shared_microphone":false,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        sql(
            r#"UPDATE transcripts SET words_json = json_insert(words_json,
                '$[#]', json('{"id":"wo1","text":"one","start_ms":6000,"end_ms":6100,"channel":0}'),
                '$[#]', json('{"id":"wo2","text":"two","start_ms":6100,"end_ms":6200,"channel":0}'),
                '$[#]', json('{"id":"wo3","text":"three","start_ms":6200,"end_ms":6300,"channel":0}'),
                '$[#]', json('{"id":"wo4","text":"four","start_ms":6300,"end_ms":6400,"channel":0}'),
                '$[#]', json('{"id":"wo5","text":"five","start_ms":6400,"end_ms":6500,"channel":0}'),
                '$[#]', json('{"id":"wo6","text":"six","start_ms":6500,"end_ms":6600,"channel":0}'),
                '$[#]', json('{"id":"wo7","text":"seven","start_ms":6600,"end_ms":6700,"channel":0}'),
                '$[#]', json('{"id":"wo8","text":"eight","start_ms":6700,"end_ms":6800,"channel":0}'),
                '$[#]', json('{"id":"wo9","text":"nine","start_ms":6800,"end_ms":6900,"channel":0}')),
              speaker_hints_json = '[{"id":"wa:provider_speaker_index","word_id":"wa","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":1}"},{"id":"wo1:provider_speaker_index","word_id":"wo1","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo2:provider_speaker_index","word_id":"wo2","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo3:provider_speaker_index","word_id":"wo3","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo4:provider_speaker_index","word_id":"wo4","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo5:provider_speaker_index","word_id":"wo5","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo6:provider_speaker_index","word_id":"wo6","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo7:provider_speaker_index","word_id":"wo7","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo8:provider_speaker_index","word_id":"wo8","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"wo9:provider_speaker_index","word_id":"wo9","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"}]',
              content_revision = content_revision + 1 WHERE id = 't'"#,
        );
        settle(
            cx,
            [
                "Speaker 1",
                "Speaker 2",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [false; 6]);

        // Words still in the journal stay out of the note's labels until they are folded, so a
        // reload for another reason must not let them make the guest the dominant voice.
        let guest_words = (0..36)
            .map(|index| anlg_transcript::FinalizedWord {
                id: format!("wg{index}"),
                text: "guest".into(),
                start_ms: 7000 + index * 50,
                end_ms: 7040 + index * 50,
                channel: 0,
                state: anlg_transcript::WordState::Final,
                speaker_index: Some(1),
            })
            .collect();
        futures::executor::block_on(
            super::super::store::TranscriptStore(runtime.clone())
                .journal(
                    "t".into(),
                    "guest-journal".into(),
                    anlg_listener_core::LiveTranscriptDelta {
                        new_words: guest_words,
                        replaced_ids: Vec::new(),
                        partials: Vec::new(),
                    },
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        sql("UPDATE session_participants SET source = 'excluded' WHERE id = 'p-ben'");
        settle(
            cx,
            [
                "Speaker 1",
                "Ana Lima",
                "Speaker 3",
                "Ana Lima",
                "Ana Lima",
                "Ana Lima",
            ],
        );
        assert_eq!(selves(cx), [false; 6]);

        // A voice assigned by hand keeps its name for live words the journal has not folded yet.
        cx.update(|_, cx| {
            let live = LiveState::global(cx).unwrap();
            live.update(cx, |state, cx| {
                let mut meeting = state.current().unwrap().clone();
                let mut segments = meeting.segments.to_vec();
                let mut unfolded = segment(
                    "g",
                    ChannelProfile::DirectMic,
                    None,
                    (9000, 9100),
                    &["Later"],
                );
                Arc::get_mut(&mut unfolded).unwrap().words[0].id = Some("wn".into());
                segments[0] = unfolded;
                meeting.segments = segments.into();
                state.set(Some(meeting), cx);
            });
        });
        futures::executor::block_on(
            super::super::store::TranscriptStore(runtime.clone())
                .journal(
                    "t".into(),
                    "assigned-journal".into(),
                    anlg_listener_core::LiveTranscriptDelta {
                        new_words: vec![anlg_transcript::FinalizedWord {
                            id: "wn".into(),
                            text: "Later".into(),
                            start_ms: 9000,
                            end_ms: 9100,
                            channel: 0,
                            state: anlg_transcript::WordState::Final,
                            speaker_index: Some(1),
                        }],
                        replaced_ids: Vec::new(),
                        partials: Vec::new(),
                    },
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        sql(
            r#"UPDATE transcripts SET speaker_hints_json = json_insert(speaker_hints_json, '$[#]', json('{"id":"wa:user_speaker_assignment","word_id":"wa","type":"user_speaker_assignment","value":"{\"human_id\":\"h-ben\",\"scope\":\"speaker\",\"channel\":0,\"speaker_index\":1}"}')), content_revision = content_revision + 1 WHERE id = 't'"#,
        );
        settle(
            cx,
            [
                "Ben Ortiz",
                "Ana Lima",
                "Speaker 3",
                "Ana Lima",
                "Ana Lima",
                "Ana Lima",
            ],
        );
        assert_eq!(selves(cx), [false; 6]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn bar_sizes_follow_shipping_layout() {
        assert_eq!(container_size(false, true), size(px(108.), px(67.)));
        assert_eq!(container_size(false, false), size(px(84.), px(67.)));
        assert_eq!(container_size(true, true), size(px(368.), px(459.)));
    }

    #[gpui::test]
    fn a_locked_app_keeps_the_live_transcript_out_of_the_floating_bar(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (_, cx) = cx.add_window_view(|_, cx| {
            let live = LiveState::install(cx);
            let mut meeting = LiveMeeting::new(
                SessionId("live-locked".into()),
                super::super::live::SessionMode::Active,
            );
            meeting.segments = Arc::from([segment(
                "a",
                ChannelProfile::DirectMic,
                None,
                (0, 1000),
                &["Quarterly", "numbers"],
            )]);
            live.update(cx, |state, cx| state.set(Some(meeting), cx));
            let mut bar = FloatingBar::new(live, cx);
            bar.set_expanded(true, cx);
            bar
        });
        cx.simulate_resize(container_size(true, true));
        let transcript_drawn = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            cx.debug_bounds("floating-transcript").is_some()
        };
        assert!(transcript_drawn(cx));

        let approve = cx.update(|_, cx| crate::application::lock::lock_for_test(cx));
        assert!(!transcript_drawn(cx));

        approve.store(true, Ordering::SeqCst);
        cx.update(|_, cx| crate::application::lock::unlock_app(cx).detach());
        assert!(transcript_drawn(cx));
    }

    #[test]
    fn floating_bar_updates_accesskit_language_and_controls_across_locale_switches() {
        use gpui::{Role, accesskit::TextDirection};

        let window = crate::ui::a11y::TestA11yWindow::open(
            container_size(false, true),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            |_, cx| {
                let live = LiveState::install(cx);
                let mut meeting = LiveMeeting::new(
                    SessionId("live-1".into()),
                    super::super::live::SessionMode::Active,
                );
                meeting.segments = Arc::from([segment(
                    "a",
                    ChannelProfile::DirectMic,
                    None,
                    (0, 1000),
                    &["Hello"],
                )]);
                live.update(cx, |state, cx| state.set(Some(meeting), cx));
                FloatingBar::new(live, cx)
            },
        );

        let assert_locale = |expected_locale: &str, expected_dir: TextDirection| {
            let tree = window.draw_tree();
            let scope = tree.root().items(Role::GenericContainer)[0];
            assert_eq!(scope.raw().language(), Some(expected_locale));
            assert_eq!(scope.raw().text_direction(), Some(expected_dir));

            let meeting = crate::i18n::t_resolved_for(expected_locale, "Meeting");
            let toolbar = tree.find(Role::Toolbar, meeting.text);
            assert_eq!(toolbar.effective_language(), Some(meeting.locale));
            assert_eq!(
                toolbar.effective_text_direction(),
                Some(if crate::i18n::is_rtl(meeting.locale) {
                    TextDirection::RightToLeft
                } else {
                    TextDirection::LeftToRight
                })
            );

            let stop_listening = crate::i18n::t_resolved_for(expected_locale, "Stop listening");
            let stop = tree.find(Role::Button, stop_listening.text);
            assert_eq!(stop.effective_language(), Some(stop_listening.locale));

            let expand = tree.find(Role::Button, "Expand");
            assert_eq!(
                expand.effective_language(),
                Some(crate::i18n::SOURCE_LOCALE)
            );
            assert_eq!(
                expand.effective_text_direction(),
                Some(TextDirection::LeftToRight)
            );
        };

        assert_locale("en", TextDirection::LeftToRight);

        for (locale, dir) in [
            ("ko", TextDirection::LeftToRight),
            ("es", TextDirection::LeftToRight),
            ("ar", TextDirection::RightToLeft),
        ] {
            window.app.update(|cx| {
                cx.set_global(crate::i18n::LocaleState::new(locale));
            });
            window.platform.dispatcher.run_until_parked();
            assert_locale(locale, dir);
        }
    }

    #[gpui::test]
    fn dragging_anywhere_on_floating_bar_moves_panel_and_suppresses_button_clicks(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (bar, cx) = cx.add_window_view(|_, cx| {
            let live = LiveState::install(cx);
            let meeting = LiveMeeting::new(
                SessionId("live-drag".into()),
                super::super::live::SessionMode::Active,
            );
            live.update(cx, |state, cx| state.set(Some(meeting), cx));
            FloatingBar::new(live, cx)
        });
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stops_counter = stops.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&bar, move |_, FloatingEvent::Stop, _| {
                stops_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        });
        cx.simulate_resize(container_size(false, true));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let stop_bounds = cx.debug_bounds("floating-stop").expect("stop bounds");
        let expand_bounds = cx.debug_bounds("floating-expand").expect("expand bounds");
        bar.read_with(cx, |bar, _| {
            bar.drag.borrow_mut().test_anchor = Some(
                crate::platform::windows::FloatingDragAnchor::new(500., 300., 450., 280.),
            );
        });
        let moved_origins = |cx: &mut gpui::VisualTestContext| {
            bar.read_with(cx, |bar, _| bar.drag.borrow().moved_origins.clone())
        };

        // Dragging from the Stop button moves the panel to the expected origins and suppresses Stop.
        let start = stop_bounds.center();
        let dragged = point(start.x + px(20.), start.y + px(10.));
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(dragged, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_move(start, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_up(start, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(moved_origins(cx), vec![(470., 290.), (450., 280.)]);
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A normal click on Stop (< 4px movement) still stops listening.
        cx.simulate_click(start, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Dragging from Expand moves the panel without expanding; clicking Expand expands.
        let expand_start = expand_bounds.center();
        cx.simulate_mouse_down(expand_start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            point(expand_start.x + px(16.), expand_start.y),
            Some(MouseButton::Left),
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(expand_start, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            moved_origins(cx),
            vec![(470., 290.), (450., 280.), (466., 280.)]
        );
        assert!(!bar.read_with(cx, |bar, _| bar.expanded()));

        cx.simulate_click(expand_start, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(bar.read_with(cx, |bar, _| bar.expanded()));

        // Expanded transcript body is also draggable across the whole panel.
        cx.simulate_resize(container_size(true, true));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let transcript = cx
            .debug_bounds("floating-transcript")
            .expect("expanded transcript bounds")
            .center();
        cx.simulate_mouse_down(transcript, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            point(transcript.x + px(24.), transcript.y - px(12.)),
            Some(MouseButton::Left),
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(transcript, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            moved_origins(cx),
            vec![(470., 290.), (450., 280.), (466., 280.), (474., 268.)]
        );
    }

    #[test]
    fn pointer_poll_continues_drag_past_panel_bounds_and_finishes_on_release() {
        use crate::platform::windows::{FloatingDragAnchor, FloatingDragPoll};

        let mut drag = FloatingDrag {
            press: Some(DragPress {
                id: 7,
                start: point(px(10.), px(10.)),
                anchor: Some(FloatingDragAnchor::new(500., 300., 450., 280.)),
                dragging: false,
                _poll: None,
            }),
            next_press_id: 7,
            suppress_click: false,
            test_anchor: None,
            moved_origins: Vec::new(),
        };

        // Small jitter below threshold keeps waiting and does not suppress clicks.
        assert_eq!(
            drag.poll_pointer(7, Some((502., 301.)), 4.0),
            FloatingDragPoll::Wait
        );
        assert!(!drag.suppressing_click());

        // Stale poll IDs from an earlier press stop without disturbing the active press.
        assert_eq!(
            drag.poll_pointer(6, Some((560., 320.)), 4.0),
            FloatingDragPoll::Stop
        );
        assert!(!drag.suppressing_click());

        // Moving past the threshold outside the panel drives native repositioning.
        assert_eq!(
            drag.poll_pointer(7, Some((560., 255.)), 4.0),
            FloatingDragPoll::Move(510, 235)
        );
        assert!(drag.suppressing_click());

        // Releasing the button finishes the press while keeping click suppression for mouse-up.
        assert_eq!(drag.poll_pointer(7, None, 4.0), FloatingDragPoll::Stop);
        assert!(drag.suppressing_click());
        drag.clear_suppressed_click();
        assert!(!drag.suppressing_click());
    }
}
