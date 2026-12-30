use std::{
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anlg_listener_core::LiveTranscriptSegment;
use anlg_transcript::{ChannelProfile, SegmentKey, SpeakerLabeler};
use desktop_runtime::SessionId;
use gpui::{
    BorderStyle, Bounds, Context, DispatchPhase, Entity, EventEmitter, FontWeight, Hsla,
    MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    Render, ScrollEvent, SharedString, Size, Subscription, Window, canvas, div, point, prelude::*,
    px, quad, rgb, size, svg,
};

use super::live::{CaptureMode, LiveMeeting, LiveState, NoteSpeakers};
use super::widgets::dancing_bars;
use crate::platform::windows::{FloatingFrame, FloatingPlacement};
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
const BUBBLE_LIMIT: usize = 200;
const BUBBLE_LINE_HEIGHT: f32 = 17.;
const BUBBLE_PADDING_Y: f32 = 8.;
const OVERLAP_MS: i64 = 300;
const OPACITY: f32 = 0.78;
const DRAG_CLICK_THRESHOLD: f32 = 4.;
pub(crate) const HOVER_OPEN_DELAY: Duration = Duration::from_millis(120);
pub(crate) const HOVER_CLOSE_DELAY: Duration = Duration::from_millis(200);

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

    fn pressed(&self) -> bool {
        self.press.is_some()
    }

    fn follow_window(&mut self, shift: Point<Pixels>, window: &Window) {
        if let Some(press) = self.press.as_mut() {
            press.start += shift;
            press.anchor = crate::platform::windows::floating_drag_anchor(window).or(press.anchor);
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

fn pointer_canvas(bar: Bounds<Pixels>, view: gpui::WeakEntity<FloatingBar>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let moved = view.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture
                    && let Some(view) = moved.upgrade()
                {
                    let hovered = bar.contains(&event.position);
                    view.update(cx, |view, cx| view.set_hovered(hovered, window, cx));
                }
            });
            window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture
                    && let Some(view) = view.upgrade()
                {
                    view.update(cx, |view, cx| view.set_hovered(false, window, cx));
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

pub fn container_size(expanded: bool, shows_expand: bool) -> Size<gpui::Pixels> {
    let (width, height) = if expanded {
        (EXPANDED_WIDTH, EXPANDED_HEIGHT)
    } else {
        (
            controls_width(shows_expand) + HORIZONTAL_PADDING * 2.,
            COMPACT_HEIGHT,
        )
    };
    size(px(width + INSET * 2.), px(height + INSET * 2.))
}

const CLIPPED_STOP: Point<Pixels> = point(px(EXPANDED_WIDTH), px(EXPANDED_HEIGHT));
const CLIPPED_WINDOW: Size<Pixels> = size(px(EXPANDED_WIDTH * 2.), px(EXPANDED_HEIGHT * 2.));

fn stop_center(shows_expand: bool) -> Point<Pixels> {
    let stop_width = if shows_expand {
        STOP_WIDTH
    } else {
        SOLO_STOP_WIDTH
    };
    point(
        px(INSET + HORIZONTAL_PADDING + stop_width / 2.),
        px(INSET + COMPACT_HEIGHT / 2.),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Surface {
    size: Size<Pixels>,
    stop: Point<Pixels>,
    expanded: bool,
    shows_expand: bool,
    zoom: f32,
    clipped: bool,
}

impl Surface {
    pub(crate) fn for_app(expanded: bool, shows_expand: bool, cx: &gpui::App) -> Self {
        Self {
            clipped: crate::platform::windows::clips_floating_panel(cx),
            ..Self::new(expanded, shows_expand, crate::zoom::factor(cx))
        }
    }

    pub(crate) fn new(expanded: bool, shows_expand: bool, zoom: f32) -> Self {
        let size = container_size(expanded, shows_expand);
        let compact = container_size(false, shows_expand);
        let center = stop_center(shows_expand);
        Self {
            size,
            stop: point(
                (size.width - compact.width) / 2. + center.x,
                size.height - compact.height + center.y,
            ),
            expanded,
            shows_expand,
            zoom,
            clipped: false,
        }
    }

    pub(crate) fn fits(&self, cx: &gpui::App) -> bool {
        self.zoom == crate::zoom::factor(cx)
    }

    pub(crate) fn size(&self) -> Size<Pixels> {
        self.size
    }

    pub(crate) fn window_size(&self) -> Size<Pixels> {
        if self.clipped {
            CLIPPED_WINDOW
        } else {
            self.size
        }
    }

    pub(crate) fn origin(&self) -> Point<Pixels> {
        if self.clipped {
            CLIPPED_STOP - self.stop
        } else {
            Point::default()
        }
    }

    pub(crate) fn stop_in_window(&self) -> Point<Pixels> {
        self.origin() + self.stop
    }

    pub(crate) fn window_origin(
        &self,
        stop: Point<Pixels>,
        work_area: Option<Bounds<Pixels>>,
    ) -> Point<Pixels> {
        let mut origin = stop - self.stop.map(|length| length * self.zoom);
        if let Some(area) = work_area {
            origin.x = origin
                .x
                .min(area.right() - self.size.width * self.zoom)
                .max(area.left());
            origin.y = origin
                .y
                .min(area.bottom() - self.size.height * self.zoom)
                .max(area.top());
        }
        origin - self.origin().map(|length| length * self.zoom)
    }

    fn same_shape(&self, other: &Self) -> bool {
        self.expanded == other.expanded
            && self.shows_expand == other.shows_expand
            && self.zoom == other.zoom
            && self.clipped == other.clipped
    }

    fn below_stop(mut self) -> Self {
        self.stop = stop_center(self.shows_expand);
        self
    }

    fn opens_above(&self) -> bool {
        self.stop.y > self.size.height / 2.
    }

    fn compact_bar(&self) -> Bounds<Pixels> {
        let compact = container_size(false, self.shows_expand);
        let origin = self.stop_in_window() - stop_center(self.shows_expand);
        Bounds::new(
            origin + point(px(INSET), px(INSET)),
            size(compact.width - px(INSET * 2.), px(COMPACT_HEIGHT)),
        )
    }

    fn bar(&self) -> Bounds<Pixels> {
        if !self.expanded {
            return self.compact_bar();
        }
        Bounds::from_corners(
            self.origin() + point(px(INSET), px(INSET)),
            self.origin() + point(self.size.width - px(INSET), self.size.height - px(INSET)),
        )
    }

    fn place(self, from: &Self, native: &FloatingPlacement) -> (FloatingFrame, Self) {
        let FloatingPlacement {
            frame, work_area, ..
        } = *native;
        let scale = native.scale;
        let units = |length: Pixels| f64::from(f32::from(length)) * scale;
        let from_scale = scale * f64::from(from.zoom / self.zoom);
        let from_stop = from.stop_in_window();
        let stop_x = frame.x + f64::from(f32::from(from_stop.x)) * from_scale;
        let stop_y = frame.y + f64::from(f32::from(from_stop.y)) * from_scale;
        let compact = container_size(false, self.shows_expand);
        let center = stop_center(self.shows_expand);
        let mut compact_frame = FloatingFrame {
            x: stop_x - units(center.x),
            y: stop_y - units(center.y),
            width: units(compact.width),
            height: units(compact.height),
        };
        if from.zoom != self.zoom {
            compact_frame.x = within(
                compact_frame.x,
                work_area.x,
                work_area.right() - compact_frame.width,
            );
            compact_frame.y = within(
                compact_frame.y,
                work_area.y,
                work_area.bottom() - compact_frame.height,
            );
        }
        if !self.expanded {
            return (self.window_frame(compact_frame, scale), self);
        }
        let above = compact_frame.bottom() - work_area.y;
        let below = work_area.bottom() - compact_frame.y;
        let opens_above = above >= units(self.size.height) || above >= below;
        let height = units(self.size.height)
            .min(if opens_above { above } else { below })
            .max(compact_frame.height)
            .ceil();
        let width = units(self.size.width)
            .min(work_area.width)
            .max(compact_frame.width)
            .ceil();
        let x = within(
            compact_frame.x + (compact_frame.width - width) / 2.,
            work_area.x,
            work_area.right() - width,
        )
        .clamp(
            (compact_frame.right() - width).min(compact_frame.x),
            compact_frame.x,
        )
        .round();
        let y = if opens_above {
            compact_frame.bottom() - height
        } else {
            compact_frame.y
        }
        .round();
        let layout = |length: f64| px((length / scale) as f32);
        let stop = point(
            layout(compact_frame.x - x) + center.x,
            layout(compact_frame.y - y) + center.y,
        );
        let surface = Self {
            size: size(layout(width), layout(height)),
            stop,
            ..self
        };
        let frame = FloatingFrame {
            x,
            y,
            width,
            height,
        };
        (surface.window_frame(frame, scale), surface)
    }

    fn window_frame(&self, frame: FloatingFrame, scale: f64) -> FloatingFrame {
        if !self.clipped {
            return frame;
        }
        let units = |length: Pixels| f64::from(f32::from(length)) * scale;
        FloatingFrame {
            x: frame.x - units(self.origin().x),
            y: frame.y - units(self.origin().y),
            width: units(CLIPPED_WINDOW.width).ceil(),
            height: units(CLIPPED_WINDOW.height).ceil(),
        }
    }
}

fn same_size(a: Size<Pixels>, b: Size<Pixels>) -> bool {
    (a.width - b.width).abs() < px(1.) && (a.height - b.height).abs() < px(1.)
}

fn within(value: f64, low: f64, high: f64) -> f64 {
    value.min(high).max(low)
}

fn mix(from: Pixels, to: Pixels, progress: f32) -> Pixels {
    from + (to - from) * progress
}

pub fn shows_expand(live: &LiveMeeting) -> bool {
    live.capture == CaptureMode::Live || live.paused.is_some()
}

pub fn transcript_allowed(live: &LiveMeeting, cx: &gpui::App) -> bool {
    shows_expand(live) && !crate::application::lock::is_gated(cx)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bubble {
    pub id: String,
    pub speaker: SharedString,
    pub text: SharedString,
    pub is_self: bool,
    unnamed: bool,
    start_ms: i64,
    end_ms: i64,
    pub overlaps_previous: bool,
    pub overlaps_next: bool,
}

impl Bubble {
    fn identity(&self) -> (bool, bool, SharedString) {
        (self.is_self, self.unnamed, self.speaker.clone())
    }
}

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

pub fn bubbles(
    segments: &[Arc<LiveTranscriptSegment>],
    labeler: &mut SpeakerLabeler,
) -> Vec<Bubble> {
    bubbles_for_locale(segments, labeler, crate::i18n::SOURCE_LOCALE, None)
}

pub fn bubbles_for_locale(
    segments: &[Arc<LiveTranscriptSegment>],
    labeler: &mut SpeakerLabeler,
    locale: &str,
    speakers: Option<&NoteSpeakers>,
) -> Vec<Bubble> {
    let start = segments.len().saturating_sub(BUBBLE_LIMIT);
    let self_label = super::speaker::self_display_label_for(
        locale,
        speakers.and_then(|speakers| speakers.self_identity.display_name()),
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
            let number = labeler.unknown_speaker_number(&anonymous(&segment.key));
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
            let (speaker, is_self, unnamed) = if let Some((label, assigned_self)) = shared {
                if *assigned_self {
                    (self_label.clone(), true, false)
                } else {
                    (label.to_string(), false, false)
                }
            } else if split {
                (unknown_speaker(locale, number), false, true)
            } else if microphone_self {
                (self_label.clone(), true, false)
            } else {
                (unknown_speaker(locale, number), false, true)
            };
            Some(Bubble {
                id: segment.id.clone(),
                speaker: speaker.into(),
                text: text.into(),
                is_self,
                unnamed,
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

fn unknown_speaker(locale: &str, number: usize) -> String {
    crate::i18n::tf_for(
        locale,
        "Speaker {number}",
        &[("number", number.to_string().as_str())],
    )
}

fn anonymous(key: &SegmentKey) -> SegmentKey {
    SegmentKey {
        speaker_human_id: None,
        ..key.clone()
    }
}

fn mark_overlaps(bubbles: &mut [Bubble]) {
    type Identity = (bool, bool, SharedString);
    fn other(boundaries: &[(Identity, i64)], bubble: &Bubble) -> Option<i64> {
        boundaries
            .iter()
            .find(|(identity, _)| *identity != bubble.identity())
            .map(|boundary| boundary.1)
    }
    fn rank(boundaries: &mut Vec<(Identity, i64)>, bubble: &Bubble, value: i64, largest: bool) {
        let better = |candidate: i64, current: i64| {
            if largest {
                candidate > current
            } else {
                candidate < current
            }
        };
        match boundaries
            .iter_mut()
            .find(|(identity, _)| *identity == bubble.identity())
        {
            Some(existing) if better(value, existing.1) => existing.1 = value,
            Some(_) => {}
            None => boundaries.push((bubble.identity(), value)),
        }
        boundaries.sort_by_key(|boundary| if largest { -boundary.1 } else { boundary.1 });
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
    pinned: bool,
    peeking: bool,
    dismissed: bool,
    hovered: bool,
    hover_task: Option<gpui::Task<()>>,
    revealed: bool,
    transition: Option<(Instant, f32)>,
    surface: Surface,
    next_surface: Option<Surface>,
    clip: Option<Surface>,
    bar: Bounds<Pixels>,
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
        let surface = Surface::new(
            false,
            live.read(cx)
                .current()
                .is_some_and(|live| transcript_allowed(live, cx)),
            crate::zoom::factor(cx),
        );
        let mut bar = Self {
            live,
            session: None,
            pinned: false,
            peeking: false,
            dismissed: false,
            hovered: false,
            hover_task: None,
            revealed: false,
            transition: None,
            surface,
            next_surface: None,
            clip: None,
            bar: surface.bar(),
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

    pub fn expanded(&self) -> bool {
        self.pinned
    }

    pub(crate) fn surface(&self) -> Surface {
        self.surface
    }

    pub(crate) fn restore(&mut self, surface: Surface, cx: &mut Context<Self>) {
        self.surface = surface;
        if surface.expanded {
            self.set_expanded(true, cx);
            self.revealed = self.pinned;
        }
    }

    pub fn set_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        let shows_expand = self.live.read(cx).current().is_some_and(shows_expand);
        let expanded = expanded && shows_expand;
        if self.pinned != expanded {
            if expanded && !self.peeking {
                self.scroll.scroll_to_bottom();
            }
            self.pinned = expanded;
            self.peeking = false;
            self.dismissed = !expanded && self.hovered;
            cx.notify();
        }
    }

    fn peek(&mut self, cx: &mut Context<Self>) {
        if self.dismissed || self.pinned || self.peeking {
            return;
        }
        self.peeking = true;
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn set_hovered(&mut self, hovered: bool, window: &Window, cx: &mut Context<Self>) {
        if self.hovered == hovered {
            return;
        }
        self.hovered = hovered;
        if hovered && self.reveal(cx) > 0. {
            self.peek(cx);
        }
        self.hover_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(delay) = this.read_with(cx, |this, _| {
                    if this.hovered {
                        HOVER_OPEN_DELAY
                    } else {
                        HOVER_CLOSE_DELAY
                    }
                }) else {
                    return;
                };
                cx.background_executor().timer(delay).await;
                if !this
                    .update_in(cx, |this, window, cx| this.follow_pointer(window, cx))
                    .unwrap_or(false)
                {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn follow_pointer(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if self.drag.borrow().pressed() {
            return true;
        }
        let native = crate::platform::windows::floating_placement(window, cx);
        if self.resizing(window.viewport_size(), native.as_ref()) {
            return true;
        }
        let inside = native
            .map(|native| native.pointer_in_window())
            .map(|(x, y)| self.bar.contains(&point(px(x), px(y))));
        if let Some(inside) = inside
            && inside != self.hovered
        {
            self.hovered = inside;
            cx.notify();
            return true;
        }
        if self.hovered {
            self.peek(cx);
        } else {
            self.peeking = false;
            self.dismissed = false;
            cx.notify();
        }
        self.hovered
    }

    fn reveal(&self, cx: &gpui::App) -> f32 {
        let target = if self.revealed { 1. } else { 0. };
        let Some((start, from)) = self.transition.filter(|_| !cx.reduce_motion()) else {
            return target;
        };
        let elapsed = cx.background_executor().now() - start;
        let duration = if self.revealed { 0.19 } else { 0.15 };
        let t = (elapsed.as_secs_f32() / duration).min(1.);
        target + (from - target) * (1. - t).powi(3)
    }

    fn set_revealed(&mut self, revealed: bool, cx: &gpui::App) {
        if self.revealed == revealed {
            return;
        }
        self.transition =
            (!cx.reduce_motion() && !cx.is_test() && !crate::platform::os::reduce_motion())
                .then(|| (cx.background_executor().now(), self.reveal(cx)));
        self.revealed = revealed;
    }

    fn fit(&mut self, wanted: Surface, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        self.adopt_surface(viewport, window);
        let superseded = self.next_surface.is_some();
        if self
            .next_surface
            .as_ref()
            .unwrap_or(&self.surface)
            .same_shape(&wanted)
        {
            return;
        }
        if self.drag.borrow().pressed() {
            window.request_animation_frame();
            return;
        }
        let native = crate::platform::windows::floating_placement(window, cx);
        if self.resizing(viewport, native.as_ref()) {
            return;
        }
        let next = if let Some(native) = native {
            let (frame, next) = wanted.place(&self.surface, &native);
            if !next.clipped || !same_size(viewport, next.window_size()) {
                crate::platform::windows::set_floating_frame(window, frame, cx);
            }
            next
        } else if viewport == wanted.size && !superseded {
            wanted
        } else {
            let next = if wanted.expanded && viewport != wanted.size {
                wanted.below_stop()
            } else {
                wanted
            };
            window.defer(cx, move |window, _| window.resize(next.size));
            next
        };
        self.next_surface = Some(next);
        self.adopt_surface(viewport, window);
    }

    fn resizing(&self, viewport: Size<Pixels>, native: Option<&FloatingPlacement>) -> bool {
        self.next_surface.is_some()
            && native.is_some_and(|native| !same_size(viewport, native.window_size()))
    }

    fn adopt_surface(&mut self, viewport: Size<Pixels>, window: &Window) {
        if let Some(next) = self
            .next_surface
            .take_if(|next| same_size(viewport, next.window_size()))
        {
            self.drag.borrow_mut().follow_window(
                next.stop_in_window() - self.surface.stop_in_window(),
                window,
            );
            self.surface = next;
        }
        if self.surface.clipped && self.clip != Some(self.surface) {
            self.clip = Some(self.surface);
            crate::platform::windows::clip_floating_panel(
                window,
                Bounds::new(self.surface.origin(), self.surface.size),
            );
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(live) = self.live.read(cx).current().cloned() else {
            return;
        };
        if self.session.as_ref() != Some(&live.session) {
            self.session = Some(live.session.clone());
            self.labeler = SpeakerLabeler::new();
            self.pinned = false;
            self.peeking = false;
            self.scroll.pin();
        }
        if self.pinned && !shows_expand(&live) {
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
            let label = previous.is_none_or(|previous| previous.identity() != bubble.identity());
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
                                    .a11y_button("Go to bottom")
                                    .a11y_language(crate::i18n::SOURCE_LOCALE)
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
                                    .child("Go to bottom")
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
    pub chip: Hsla,
    pub chip_stroke: Hsla,
    bubble_speaker: Hsla,
    bubble_overlap_icon: Hsla,
    bubble_text: Hsla,
    bubble_self: Hsla,
    bubble_self_text: Hsla,
    bubble_self_overlap: Hsla,
    bubble_other: Hsla,
    overlap: Hsla,
}

fn palette(dark: bool) -> Palette {
    palette_with(dark, OPACITY)
}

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
        chip: if dark { rgb(0x2e2e2b) } else { rgb(0xf2f2ed) }.into(),
        chip_stroke: if dark { rgb(0x5c5c57) } else { rgb(0xc2bfb8) }.into(),
        bubble_speaker: content.opacity(pick(0.88, 0.78)),
        bubble_overlap_icon: content.opacity(pick(0.72, 0.62)),
        bubble_text: content,
        bubble_self: rgb(0x2563eb).into(),
        bubble_self_text: gpui::white(),
        bubble_self_overlap: gpui::white().opacity(0.6),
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

fn bubble_shape(background: Hsla, border: Option<Hsla>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let single_line =
                bounds.size.height < px(1.5 * BUBBLE_LINE_HEIGHT + 2. * BUBBLE_PADDING_Y);
            window.paint_quad(
                quad(
                    bounds,
                    radius::clamped_quad_radii(
                        if single_line {
                            radius::FULL
                        } else {
                            radius::XL
                        },
                        bounds.size,
                    ),
                    background,
                    px(if border.is_some() { 1. } else { 0. }),
                    border.unwrap_or_default(),
                    BorderStyle::Solid,
                )
                .corner_smoothing(radius::SMOOTHING),
            );
        },
    )
    .absolute()
    .inset_0()
}

fn bubble_row(bubble: &Bubble, label: bool, palette: &Palette) -> impl IntoElement {
    let overlapping = bubble.overlaps_previous || bubble.overlaps_next;
    let (background, text, overlap) = if bubble.is_self {
        (
            palette.bubble_self,
            palette.bubble_self_text,
            palette.bubble_self_overlap,
        )
    } else {
        (palette.bubble_other, palette.bubble_text, palette.overlap)
    };
    let content = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .map(|view| {
            if bubble.is_self {
                view.items_end()
            } else {
                view.items_start()
            }
        })
        .when(label || overlapping, |view| {
            view.child(
                div()
                    .max_w_full()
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
                .relative()
                .min_w_0()
                .max_w_full()
                .px(px(12.))
                .py(px(BUBBLE_PADDING_Y))
                .text_size(px(13.))
                .line_height(px(BUBBLE_LINE_HEIGHT))
                .text_color(text)
                .child(bubble_shape(background, overlapping.then_some(overlap)))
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
        let shows_expand = transcript_allowed(&live, cx);
        let open = shows_expand && (self.pinned || self.peeking);
        if !shows_expand {
            self.revealed = false;
            self.transition = None;
        } else if !open {
            self.set_revealed(false, cx);
        }
        self.fit(
            Surface::for_app(open || self.reveal(cx) > 0., shows_expand, cx),
            window,
            cx,
        );
        if open && self.surface.expanded {
            self.set_revealed(true, cx);
        }
        let surface = self.surface;
        let reveal = self.reveal(cx);
        if reveal > 0. && reveal < 1. {
            window.request_animation_frame();
        }
        let emphasis = if self.hovered && (self.dismissed || !shows_expand) {
            1.
        } else if self.pinned && !self.hovered {
            0.
        } else {
            reveal
        };
        let stop_center = surface.stop_in_window();
        let compact_bar = surface.compact_bar();
        let full_bar = surface.bar();
        let bar = Bounds::from_corners(
            point(
                mix(compact_bar.left(), full_bar.left(), reveal),
                mix(compact_bar.top(), full_bar.top(), reveal),
            ),
            point(
                mix(compact_bar.right(), full_bar.right(), reveal),
                mix(compact_bar.bottom(), full_bar.bottom(), reveal),
            ),
        );
        self.bar = bar;
        let bar_radius = mix(px(COMPACT_HEIGHT / 2.), radius::XL, reveal);
        let glass_dark = crate::platform::windows::sync_floating_glass_backdrop(
            window,
            Some(crate::platform::windows::FloatingGlassBackdrop {
                x: f32::from(bar.left()),
                y: f32::from(surface.window_size().height - bar.bottom()),
                width: f32::from(bar.size.width),
                height: f32::from(bar.size.height),
                corner_radius: f32::from(bar_radius),
                dark,
                interactive: !open,
            }),
            crate::zoom::factor(cx),
        );
        let native_glass = glass_dark.is_some();
        let palette = palette(glass_dark.unwrap_or(dark));
        let stop_hovered = self.stop_hovered && self.hovered;
        let error = live.warning.is_some();
        let setup_required = matches!(live.capture, CaptureMode::SetupRequired(_));
        let alert = error || setup_required;
        let accent: Hsla = rgb(if error { ERROR_ACCENT } else { ACCENT }).into();
        let notice = live.warning.clone().or_else(|| live.paused.clone());
        let stop_width = if shows_expand {
            STOP_WIDTH
        } else {
            SOLO_STOP_WIDTH
        };
        let stop_recording = crate::i18n::t_resolved("Stop recording", cx);
        let stop_text = crate::i18n::t("Stop", cx);
        let stop = div()
            .id("floating-stop")
            .debug_selector(|| "floating-stop".into())
            .a11y_button(stop_recording.text)
            .a11y_language(stop_recording.locale)
            .when(setup_required, |stop| {
                stop.aria_description(crate::i18n::t("Recording without a transcript", cx))
            })
            .w(px(stop_width))
            .h(px(ICON_SIZE))
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .justify_center()
            .when(stop_hovered || !native_glass, |stop| {
                stop.bg(if stop_hovered {
                    Hsla::from(rgb(ACCENT)).opacity(0.18)
                } else {
                    palette.control
                })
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
                if stop_hovered {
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
        let (expand_label, expand_locale, expand_icon) = if self.pinned && shows_expand {
            (
                "Collapse",
                crate::i18n::SOURCE_LOCALE,
                "meeting/ArrowShrinkIcon.svg",
            )
        } else if open && surface.expanded {
            let pin = crate::i18n::t_resolved("Pin", cx);
            (pin.text, pin.locale, "workspace/PinIcon.svg")
        } else {
            (
                "Expand",
                crate::i18n::SOURCE_LOCALE,
                "meeting/ArrowExpandIcon.svg",
            )
        };
        let controls = div()
            .absolute()
            .left(stop_center.x - px(stop_width / 2.))
            .top(stop_center.y - px(COMPACT_HEIGHT / 2.))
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
                        .a11y_button(expand_label)
                        .a11y_language(expand_locale)
                        .aria_expanded(open)
                        .size(px(ICON_SIZE))
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(self.hovered, |button| {
                            button.hover(|style| style.bg(palette.control))
                        })
                        .child(icon(expand_icon, 14., palette.content))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.drag.borrow().suppressing_click() {
                                return;
                            }
                            this.set_expanded(!this.pinned, cx);
                        })),
                )
            });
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
                .child(floating_drag_canvas(self.drag.clone()))
                .child(pointer_canvas(bar, cx.weak_entity()))
                .child(
                    div()
                        .absolute()
                        .left(bar.left())
                        .top(bar.top())
                        .w(bar.size.width)
                        .h(bar.size.height)
                        .overflow_hidden()
                        .rounded(bar_radius)
                        .when(!native_glass, |view| {
                            view.bg(palette.surface.opacity(
                                1. + (palette.envelope.a / palette.surface.a - 1.) * emphasis,
                            ))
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
                        .when(shows_expand && surface.expanded, |view| {
                            let top = if surface.opens_above() {
                                full_bar.top()
                            } else {
                                full_bar.top() + px(COMPACT_HEIGHT)
                            };
                            view.child(
                                div()
                                    .absolute()
                                    .left(full_bar.left() - bar.left())
                                    .top(top - bar.top())
                                    .w(full_bar.size.width)
                                    .h(full_bar.size.height - px(COMPACT_HEIGHT))
                                    .opacity(((reveal - 0.35) / 0.65).clamp(0., 1.))
                                    .child(self.expanded_panel(&palette, notice, cx)),
                            )
                        }),
                )
                .child(controls),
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
        let later = super::bubbles(&segments[2..3], &mut labeler);
        assert_eq!(later[0].speaker.as_ref(), "Speaker 3");
    }

    #[test]
    fn captions_number_voices_in_the_app_language_and_keep_saved_names() {
        let named = |id: &str, name: &str| (id.to_owned(), (SharedString::from(name), false));
        let speakers = NoteSpeakers {
            assigned: [named("w1", "Speaker 2"), named("w2", "You")].into(),
            ..Default::default()
        };
        let turn = |id: &str, channel, speaker, start: i64, word: Option<&str>| {
            let mut segment = segment(id, channel, speaker, (start, start + 100), &["Hi"]);
            Arc::get_mut(&mut segment).unwrap().words[0].id = word.map(Into::into);
            segment
        };
        let segments = [
            turn("mic", ChannelProfile::DirectMic, None, 0, None),
            turn("a", ChannelProfile::RemoteParty, Some(0), 1000, None),
            turn("b", ChannelProfile::RemoteParty, Some(1), 2000, Some("w1")),
            turn("c", ChannelProfile::RemoteParty, Some(2), 3000, Some("w2")),
        ];
        let labels = |locale| {
            bubbles_for_locale(
                &segments,
                &mut SpeakerLabeler::new(),
                locale,
                Some(&speakers),
            )
            .into_iter()
            .map(|bubble| bubble.speaker.to_string())
            .collect::<Vec<_>>()
        };

        assert_eq!(labels("ko"), ["나", "화자 2", "Speaker 2", "You"]);
        assert_eq!(labels("en"), ["You", "Speaker 2", "Speaker 2", "You"]);
    }

    #[test]
    fn a_contact_named_like_an_automatic_label_still_overlaps_that_voice() {
        for (locale, name) in [("ko", "화자 2"), ("en", "Speaker 2")] {
            let speakers = NoteSpeakers {
                assigned: [("w1".to_owned(), (SharedString::from(name), false))].into(),
                ..Default::default()
            };
            let mut named = segment(
                "named",
                ChannelProfile::RemoteParty,
                Some(0),
                (0, 2000),
                &["Hi"],
            );
            Arc::get_mut(&mut named).unwrap().words[0].id = Some("w1".into());
            let unnamed = segment(
                "unnamed",
                ChannelProfile::RemoteParty,
                Some(1),
                (1000, 3000),
                &["Hello"],
            );
            let bubbles = bubbles_for_locale(
                &[named, unnamed],
                &mut SpeakerLabeler::new(),
                locale,
                Some(&speakers),
            );
            assert_eq!(bubbles[0].speaker, bubbles[1].speaker);
            assert!(bubbles[0].overlaps_next && bubbles[1].overlaps_previous);
        }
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
                "Speaker 4",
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

        sql(
            "INSERT INTO humans (id, name) VALUES ('00000000-0000-0000-0000-000000000000', 'Alex Rivera')",
        );
        settle(
            cx,
            [
                "Alex Rivera (You)",
                "Ben Ortiz",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        let sign_in = |cx: &mut gpui::VisualTestContext, user: Option<&'static str>| {
            use crate::product::account::{Account, User};
            cx.update(|_, cx| {
                cx.set_global(Account {
                    user: user.map(|id| User {
                        id: id.into(),
                        email: None,
                        created_at: None,
                    }),
                    ..Default::default()
                });
                let live = bar.read(cx).live.clone();
                live.update(cx, |live, cx| live.follow_account(&runtime, cx));
            });
        };
        sign_in(cx, Some("h-ana"));
        bar.read_with(cx, |bar, _| assert_eq!(bar.bubbles[0].speaker, "You"));
        settle(
            cx,
            [
                "Ana Lima (You)",
                "Ben Ortiz",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        sign_in(cx, None);
        sql("DELETE FROM humans WHERE id = '00000000-0000-0000-0000-000000000000'");

        sql(r#"INSERT INTO app_settings (id, value_json) VALUES ('self_human_id', '"h-ben"')"#);
        settle(
            cx,
            [
                "Ben Ortiz (You)",
                "Ben Ortiz (You)",
                "Speaker 3",
                "Speaker 4",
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

        sql(
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":1000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]},{"start_ms":1000,"end_ms":7000,"active_call":false,"calendar_call":false,"mic_isolated":true,"shared_microphone":false,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        settle(
            cx,
            [
                "Speaker 1",
                "Ben Ortiz (You)",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [false, true, false, false, false, false]);
        for user in [Some("h-ana"), None] {
            sign_in(cx, user);
            bar.read_with(cx, |bar, _| {
                assert_eq!(bar.bubbles[0].speaker, "Speaker 1");
                assert_eq!(bar.bubbles[1].speaker, "Ben Ortiz (You)");
            });
        }
        sql(
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":1000,"active_call":false,"calendar_call":false,"mic_isolated":true,"shared_microphone":false,"title":"","self_names":[],"participants":[]},{"start_ms":1000,"end_ms":7000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        settle(
            cx,
            [
                "Ben Ortiz (You)",
                "Ben Ortiz (You)",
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
                "Speaker 2",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [false; 6]);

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
                "Speaker 2",
                "Speaker 3",
                "Speaker 4",
                "Speaker 2",
                "Speaker 2",
            ],
        );
        assert_eq!(selves(cx), [false; 6]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn bar_sizes_follow_shipping_layout() {
        assert_eq!(container_size(false, true), size(px(108.), px(46.)));
        assert_eq!(container_size(false, false), size(px(84.), px(46.)));
        assert_eq!(container_size(true, true), size(px(368.), px(438.)));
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

    #[gpui::test]
    fn live_bubble_pill_becomes_a_squircle_when_its_caption_wraps(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (bar, cx) = cx.add_window_view(|_, cx| {
            let live = LiveState::install(cx);
            FloatingBar::new(live, cx)
        });
        cx.simulate_resize(container_size(true, true));
        let mut painted = |words: &[&str]| {
            bar.update(cx, |bar, cx| {
                let mut meeting = LiveMeeting::new(
                    SessionId("live-bubbles".into()),
                    super::super::live::SessionMode::Active,
                );
                meeting.segments = Arc::from([
                    segment("a", ChannelProfile::DirectMic, None, (0, 1000), words),
                    segment(
                        "b",
                        ChannelProfile::RemoteParty,
                        Some(1),
                        (2000, 3000),
                        words,
                    ),
                ]);
                bar.live
                    .update(cx, |state, cx| state.set(Some(meeting), cx));
            });
            cx.run_until_parked();
            bar.update(cx, |bar, cx| bar.set_expanded(true, cx));
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let colors = palette(false);
                [colors.bubble_self, colors.bubble_other].map(|background| {
                    window
                        .painted_quads()
                        .into_iter()
                        .find(|quad| {
                            quad.background == background.into()
                                && quad.corner_radii.top_left.as_f32() > 0.
                        })
                        .expect("painted bubble")
                })
            })
        };

        let short = painted(&["네,", "좋아요"]);
        let long = painted(&["금요일에", "디자인", "검토를", "같이", "진행해요"].repeat(3));
        for (single, wrapped) in short.into_iter().zip(long) {
            let radius = single.corner_radii.top_left.as_f32();
            assert_eq!(radius * 2., single.bounds.size.height.as_f32());
            assert!(wrapped.bounds.size.height > single.bounds.size.height);
            assert!(wrapped.corner_radii.top_left.as_f32() < radius);
            assert!(wrapped.corner_smoothing > 0.);
        }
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

            let stop_recording = crate::i18n::t_resolved_for(expected_locale, "Stop recording");
            let stop = tree.find(Role::Button, stop_recording.text);
            assert_eq!(stop.effective_language(), Some(stop_recording.locale));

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

    #[test]
    fn opening_the_transcript_never_moves_stop_and_stays_on_screen() {
        let work_area = |width, height| FloatingFrame {
            x: 0.,
            y: 0.,
            width,
            height,
        };
        for (scale, screen, (x, y), above) in [
            (1., work_area(1440., 900.), (666., 825.), true),
            (1., work_area(1440., 900.), (0., 825.), true),
            (1., work_area(1440., 900.), (1332., 400.), true),
            (1., work_area(1440., 900.), (666., 0.), false),
            (1., work_area(800., 400.), (300., 300.), true),
            (1.5625, work_area(1920., 1080.), (3., 969.), true),
            (2., work_area(2880., 1800.), (2664., 1.), false),
        ] {
            let compact = Surface::new(false, true, 1.);
            let native = FloatingPlacement {
                frame: FloatingFrame {
                    x,
                    y,
                    width: 108. * scale,
                    height: 46. * scale,
                },
                work_area: screen,
                pointer: (0., 0.),
                scale,
            };
            let stop = |surface: &Surface, frame: &FloatingFrame| {
                (
                    frame.x + f64::from(f32::from(surface.stop_in_window().x)) * scale,
                    frame.y + f64::from(f32::from(surface.stop_in_window().y)) * scale,
                )
            };
            let near = |a: (f64, f64), b: (f64, f64)| {
                assert!(
                    (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01,
                    "{a:?} moved to {b:?} from ({x}, {y}) at {scale}"
                );
            };
            let before = stop(&compact, &native.frame);
            let (frame, open) = Surface::new(true, true, 1.).place(&compact, &native);
            near(before, stop(&open, &frame));
            assert_eq!(open.opens_above(), above, "({x}, {y}) at {scale}");
            assert!(frame.x >= 0. && frame.right() <= screen.width + 0.5);
            assert!(frame.y >= 0. && frame.bottom() <= screen.height + 1.);

            let (closed, _) = compact.place(&open, &FloatingPlacement { frame, ..native });
            near((x, y), (closed.x, closed.y));
        }
    }

    #[test]
    fn a_bar_reopened_at_a_larger_zoom_keeps_stop_on_screen() {
        let work_area = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        let surface = Surface {
            clipped: true,
            ..Surface::new(false, true, 2.)
        };
        let reopened = |stop: Point<Pixels>| {
            let origin = surface.window_origin(stop, Some(work_area));
            let visible = Bounds::new(
                origin + surface.origin().map(|length| length * 2.),
                surface.size().map(|length| length * 2.),
            );
            assert_eq!(visible.intersect(&work_area), visible);
            origin + surface.stop_in_window().map(|length| length * 2.)
        };
        reopened(stop_center(true));
        reopened(work_area.bottom_right() - stop_center(true));
        assert_eq!(reopened(work_area.center()), work_area.center());
    }

    #[gpui::test]
    fn hovering_opens_the_transcript_around_a_clickable_stop_until_the_pointer_leaves(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (bar, cx) = cx.add_window_view(|_, cx| {
            let live = LiveState::install(cx);
            let meeting = LiveMeeting::new(
                SessionId("live-hover".into()),
                super::super::live::SessionMode::Active,
            );
            live.update(cx, |state, cx| state.set(Some(meeting), cx));
            FloatingBar::new(live, cx)
        });
        let stops = Rc::new(std::cell::Cell::new(0));
        let counter = stops.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&bar, move |_, FloatingEvent::Stop, _| {
                counter.set(counter.get() + 1);
            })
        });
        let draw = |cx: &mut gpui::VisualTestContext, expanded: bool| {
            cx.run_until_parked();
            cx.simulate_resize(container_size(expanded, true));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        };
        let wait = |cx: &mut gpui::VisualTestContext, delay: Duration| {
            cx.executor().advance_clock(delay);
            cx.run_until_parked();
        };
        let hover = |cx: &mut gpui::VisualTestContext, position: Point<Pixels>| {
            cx.simulate_mouse_move(position, None, gpui::Modifiers::none());
        };
        let transcript =
            |cx: &mut gpui::VisualTestContext| cx.debug_bounds("floating-transcript").is_some();
        let panel = |cx: &mut gpui::VisualTestContext| bar.read_with(cx, |bar, _| bar.bar);
        let outside = point(px(-10.), px(-10.));

        draw(cx, false);
        let stop = cx.debug_bounds("floating-stop").expect("stop bounds");

        hover(cx, stop.center());
        wait(cx, HOVER_OPEN_DELAY / 2);
        hover(cx, outside);
        wait(cx, HOVER_CLOSE_DELAY * 2);
        draw(cx, false);
        assert!(!transcript(cx), "crossing the bar leaves it compact");

        hover(cx, stop.center());
        cx.simulate_mouse_down(stop.center(), MouseButton::Left, gpui::Modifiers::none());
        wait(cx, HOVER_OPEN_DELAY * 2);
        draw(cx, false);
        assert!(!transcript(cx), "a press holds the bar still");
        cx.simulate_mouse_up(stop.center(), MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(stops.get(), 1);

        wait(cx, HOVER_OPEN_DELAY);
        draw(cx, true);
        assert!(transcript(cx));
        let hovered_panel = panel(cx);
        assert_eq!(cx.debug_bounds("floating-stop"), Some(stop));
        assert!(!bar.read_with(cx, |bar, _| bar.expanded()));
        cx.simulate_click(stop.center(), gpui::Modifiers::none());
        assert_eq!(stops.get(), 2);

        hover(cx, outside);
        wait(cx, HOVER_CLOSE_DELAY / 2);
        hover(cx, stop.center());
        wait(cx, HOVER_CLOSE_DELAY);
        draw(cx, true);
        assert!(transcript(cx), "a quick return keeps it open");

        let expand = cx.debug_bounds("floating-expand").expect("expand bounds");
        cx.simulate_click(expand.center(), gpui::Modifiers::none());
        hover(cx, outside);
        wait(cx, HOVER_CLOSE_DELAY * 2);
        draw(cx, true);
        assert!(transcript(cx), "a pinned transcript outlives the hover");
        assert_eq!(
            panel(cx),
            hovered_panel,
            "hover adds no strip above the captions"
        );

        hover(cx, expand.center());
        cx.simulate_click(expand.center(), gpui::Modifiers::none());
        wait(cx, HOVER_OPEN_DELAY * 2);
        draw(cx, false);
        assert!(!transcript(cx), "collapsing wins over the resting pointer");
        assert_eq!(cx.debug_bounds("floating-stop"), Some(stop));
    }

    #[gpui::test]
    fn the_transcript_opens_after_the_window_ignored_a_resize(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (bar, cx) = cx.add_window_view(|_, cx| FloatingBar::new(LiveState::install(cx), cx));
        cx.simulate_resize(container_size(true, true));
        let meeting = LiveMeeting::new(
            SessionId("live-ignored-resize".into()),
            super::super::live::SessionMode::Active,
        );
        let live = bar.read_with(cx, |bar, _| bar.live.clone());
        live.update(cx, |state, cx| state.set(Some(meeting), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("floating-transcript").is_none());

        bar.update(cx, |bar, cx| bar.set_expanded(true, cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("floating-transcript").is_some());
    }

    #[gpui::test]
    fn the_hovered_bar_keeps_its_size_and_settles_when_the_pointer_leaves_the_window(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (bar, cx) = cx.add_window_view(|_, cx| {
            let live = LiveState::install(cx);
            let mut meeting = LiveMeeting::new(
                SessionId("live-leave".into()),
                super::super::live::SessionMode::Active,
            );
            meeting.capture = CaptureMode::RecordOnly;
            live.update(cx, |state, cx| state.set(Some(meeting), cx));
            FloatingBar::new(live, cx)
        });
        let redraw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                bar.update(cx, |_, cx| cx.notify());
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.run_until_parked();
            }
            bar.read_with(cx, |bar, _| (bar.hovered, bar.bar))
        };
        cx.simulate_resize(container_size(false, false));
        let (_, resting) = redraw(cx);
        let inside = cx
            .debug_bounds("floating-stop")
            .expect("stop bounds")
            .center();
        cx.simulate_mouse_move(inside, None, gpui::Modifiers::none());
        assert_eq!(redraw(cx), (true, resting));
        cx.simulate_event(MouseExitEvent {
            position: inside,
            pressed_button: None,
            modifiers: gpui::Modifiers::none(),
        });
        assert_eq!(redraw(cx), (false, resting));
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

        let start = stop_bounds.center();
        let dragged = point(start.x + px(20.), start.y + px(10.));
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(dragged, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_move(start, Some(MouseButton::Left), gpui::Modifiers::none());
        cx.simulate_mouse_up(start, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(moved_origins(cx), vec![(470., 290.), (450., 280.)]);
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 0);

        cx.simulate_click(start, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);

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

        assert_eq!(
            drag.poll_pointer(7, Some((502., 301.)), 4.0),
            FloatingDragPoll::Wait
        );
        assert!(!drag.suppressing_click());

        assert_eq!(
            drag.poll_pointer(6, Some((560., 320.)), 4.0),
            FloatingDragPoll::Stop
        );
        assert!(!drag.suppressing_click());

        assert_eq!(
            drag.poll_pointer(7, Some((560., 255.)), 4.0),
            FloatingDragPoll::Move(510, 235)
        );
        assert!(drag.suppressing_click());

        assert_eq!(drag.poll_pointer(7, None, 4.0), FloatingDragPoll::Stop);
        assert!(drag.suppressing_click());
        drag.clear_suppressed_click();
        assert!(!drag.suppressing_click());
    }
}
