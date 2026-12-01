//! Cross-element drag selection, copy, and inline-code pill rendering for read-only text views
//! (changelog, chat markdown, and transcript).

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
    time::Duration,
};

use gpui::{
    AnyElement, Bounds, Context, CursorStyle, DispatchPhase, Hitbox, HitboxBehavior, Hsla,
    MouseMoveEvent, Pixels, Point, SharedString, StyledText, Task, TextLayout, Window, canvas, div,
    fill, point, prelude::*, px, rgb, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::ui::theme::{Theme, radius};

/// Squared pixel movement threshold before a pointer jitter inside one byte counts as a drag.
const DRAG_THRESHOLD_SQ: f32 = 16.0;

/// Default fallback double-click interval when the platform reports zero or an invalid value,
/// and the deterministic interval used by unit tests.
#[cfg(any(test, not(target_os = "linux")))]
const DEFAULT_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Matches `gpui_linux::linux::platform::DOUBLE_CLICK_INTERVAL` used by GPUI's X11 and Wayland
/// click classifiers.
#[cfg(all(not(test), target_os = "linux"))]
const LINUX_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);

#[cfg(any(test, target_os = "macos"))]
fn double_click_interval_from_secs(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|duration| !duration.is_zero())
        .unwrap_or(DEFAULT_DOUBLE_CLICK_INTERVAL)
}

#[cfg(any(test, target_os = "windows"))]
fn double_click_interval_from_ms(ms: u32) -> Duration {
    if ms == 0 {
        DEFAULT_DOUBLE_CLICK_INTERVAL
    } else {
        Duration::from_millis(u64::from(ms))
    }
}

#[cfg(target_os = "macos")]
fn macos_double_click_interval() -> Duration {
    use objc2::{class, msg_send};

    // Matches AppKit's `NSEvent.clickCount` classifier forwarded by `gpui_macos`.
    let secs: f64 = unsafe { msg_send![class!(NSEvent), doubleClickInterval] };
    double_click_interval_from_secs(secs)
}

#[cfg(target_os = "windows")]
fn windows_double_click_interval() -> Duration {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;

    // Matches `gpui_windows`'s `ClickState` classifier.
    double_click_interval_from_ms(unsafe { GetDoubleClickTime() })
}

/// Returns the double-click interval used by GPUI's click classifier on the current platform so
/// single-click activations (links, transcript word-seek) wait long enough for a second press
/// (`click_count == 2`) to cancel activation and select the word instead.
pub fn platform_double_click_interval() -> Duration {
    #[cfg(test)]
    {
        DEFAULT_DOUBLE_CLICK_INTERVAL
    }
    #[cfg(all(not(test), target_os = "macos"))]
    {
        macos_double_click_interval()
    }
    #[cfg(all(not(test), target_os = "windows"))]
    {
        windows_double_click_interval()
    }
    #[cfg(all(not(test), target_os = "linux"))]
    {
        LINUX_DOUBLE_CLICK_INTERVAL
    }
    #[cfg(all(
        not(test),
        not(any(target_os = "macos", target_os = "windows", target_os = "linux"))
    ))]
    {
        DEFAULT_DOUBLE_CLICK_INTERVAL
    }
}

/// A point in rendered selectable text: an element key and a UTF-8 byte offset in its text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Caret {
    pub key: SharedString,
    pub byte: usize,
}

/// Explicit selection state machine for drag-selectable read-only views.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SelectionState {
    #[default]
    Idle,
    Dragging {
        anchor: Caret,
        head: Caret,
        moved: bool,
    },
    Selected {
        anchor: Caret,
        head: Caret,
    },
}

impl SelectionState {
    pub fn endpoints(&self) -> Option<(&Caret, &Caret)> {
        match self {
            Self::Idle => None,
            Self::Dragging { anchor, head, .. } | Self::Selected { anchor, head } => {
                Some((anchor, head))
            }
        }
    }

    pub fn is_dragging(&self) -> bool {
        matches!(self, Self::Dragging { .. })
    }

    pub fn has_selection(&self) -> bool {
        matches!(
            self,
            Self::Selected { anchor, head } | Self::Dragging { anchor, head, .. }
                if anchor != head
        )
    }
}

/// A selectable text element as last painted, in document order.
#[derive(Clone)]
pub struct Painted {
    pub key: SharedString,
    pub text: SharedString,
    pub layout: TextLayout,
    /// Effective visible clip bounds (`layout.bounds().intersect(&content_mask.bounds)`).
    pub visible_bounds: Bounds<Pixels>,
    /// GPUI hitbox for occlusion- and clip-aware direct pointer hit tests.
    pub hitbox: Option<Hitbox>,
    pub links: Vec<(Range<usize>, SharedString)>,
    pub code_ranges: Vec<Range<usize>>,
    /// Sorted byte ranges of synthetic padding omitted when copying text.
    pub pad_ranges: Vec<Range<usize>>,
}

impl Painted {
    fn contains_visible(&self, position: Point<Pixels>, window: &Window) -> bool {
        if !self.visible_bounds.contains(&position) {
            return false;
        }
        self.hitbox
            .as_ref()
            .is_none_or(|hitbox| hitbox.is_hovered_at(position, window))
    }
}

/// Per-frame render snapshot passed into selectable text elements.
#[derive(Clone)]
pub struct SelectionRender {
    pub state: SelectionState,
    pub texts: Rc<RefCell<Vec<Painted>>>,
}

/// Visual style for inline code pills painted behind text runs.
#[derive(Clone, Copy, Debug)]
pub struct CodePillStyle {
    pub background: Hsla,
    pub border: Hsla,
}

/// Inline code span metadata for pill painting and synthetic pad stripping.
pub struct CodeSpans {
    pub ranges: Vec<Range<usize>>,
    pub pad_ranges: Vec<Range<usize>>,
    pub pill: CodePillStyle,
}

/// Subtle muted pill styling with crisp contrast in both light and dark themes.
pub fn code_pill_style(colors: &Theme, dark: bool) -> CodePillStyle {
    CodePillStyle {
        background: if dark { colors.muted } else { colors.accent },
        border: colors.border,
    }
}

/// Selection highlight color with legible contrast in both light and dark themes.
pub fn selection_color(dark: bool) -> Hsla {
    if dark {
        rgb(0x264f78).into()
    } else {
        rgb(0xafd3fa).into()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum DragGranularity {
    #[default]
    Char,
    Word {
        origin_anchor: Caret,
        origin_head: Caret,
    },
    Block {
        origin_key: SharedString,
    },
}

/// Owns cross-element text selection state and painted text layouts for a view.
pub struct TextSelection {
    state: SelectionState,
    /// Last completed paint frame's elements, preserved as fallback between `render` and `paint`.
    painted: Rc<RefCell<Vec<Painted>>>,
    /// Target buffer that the current frame's paint pass appends into.
    painting: Rc<RefCell<Vec<Painted>>>,
    /// Marks the current frame's paint pass complete so empty frames supersede prior layouts.
    painting_completed: Rc<Cell<bool>>,
    granularity: DragGranularity,
    press_origin: Option<Point<Pixels>>,
    press_glyph: Option<(SharedString, usize)>,
    pending_activation: Option<Task<()>>,
    pending_activation_active: Rc<Cell<bool>>,
    activation_generation: Rc<Cell<u64>>,
    separator: &'static str,
}

impl Default for TextSelection {
    fn default() -> Self {
        Self::new()
    }
}

impl TextSelection {
    pub fn new() -> Self {
        Self {
            state: SelectionState::Idle,
            painted: Rc::default(),
            painting: Rc::default(),
            painting_completed: Rc::new(Cell::new(false)),
            granularity: DragGranularity::Char,
            press_origin: None,
            press_glyph: None,
            pending_activation: None,
            pending_activation_active: Rc::new(Cell::new(false)),
            activation_generation: Rc::new(Cell::new(0)),
            separator: "\n",
        }
    }

    /// Sets the separator inserted between distinct painted elements when copying.
    pub fn with_separator(mut self, separator: &'static str) -> Self {
        self.separator = separator;
        self
    }

    pub fn is_dragging(&self) -> bool {
        self.state.is_dragging()
    }

    pub fn has_selection(&self) -> bool {
        self.state.has_selection() && self.selection_is_valid()
    }

    /// Advances the double-buffered painted-element list before rendering a new frame.
    /// Keeps the previous frame's painted list available until the new frame finishes painting
    /// so back-to-back pointer events between `render` and `paint` never lose hit-testing, while
    /// completed frames with zero selectable elements cleanly supersede earlier layouts.
    pub fn prepare_render(&mut self) {
        if self.painting_completed.get() || !self.painting.borrow().is_empty() {
            self.painted = std::mem::take(&mut self.painting);
            self.painting_completed = Rc::new(Cell::new(false));
            self.validate_selection();
        } else {
            self.painting = Rc::default();
            self.painting_completed = Rc::new(Cell::new(false));
        }
    }

    /// Returns the render snapshot to pass to selectable text elements in the current frame.
    pub fn render(&self) -> SelectionRender {
        SelectionRender {
            state: self.state.clone(),
            texts: self.painting.clone(),
        }
    }

    /// Invisible trailing element that marks the current frame's paint pass complete so empty
    /// frames (zero selectable elements) supersede any previously painted layouts.
    #[must_use]
    pub fn paint_boundary(&self) -> AnyElement {
        let completed = self.painting_completed.clone();
        canvas(
            |_, _, _| (),
            move |_, (), _, _| {
                completed.set(true);
            },
        )
        .absolute()
        .size_0()
        .into_any_element()
    }

    /// Returns the most recently painted elements in document order.
    pub fn current_painted(&self) -> Rc<RefCell<Vec<Painted>>> {
        if self.painting_completed.get() || !self.painting.borrow().is_empty() {
            self.painting.clone()
        } else {
            self.painted.clone()
        }
    }

    /// Clears the selection state and cancels any pending single-click activation.
    /// Returns `true` if a valid selection, drag, or pending activation was active.
    pub fn clear(&mut self) -> bool {
        let had = self.selection_is_valid() || self.pending_activation_active.get();
        self.state = SelectionState::Idle;
        self.granularity = DragGranularity::Char;
        self.press_origin = None;
        self.press_glyph = None;
        self.cancel_pending_activation();
        had
    }

    /// Clears selection state, pending activations, and cached painted layouts (e.g. when a view
    /// switches conversations or stops displaying selectable text).
    pub fn reset(&mut self) {
        self.clear();
        self.painted = Rc::default();
        self.painting = Rc::default();
        self.painting_completed = Rc::new(Cell::new(false));
    }

    pub fn clear_pending_click(&mut self) {
        self.press_glyph = None;
        self.cancel_pending_activation();
    }

    pub fn cancel_pending_activation(&mut self) {
        self.activation_generation
            .set(self.activation_generation.get().wrapping_add(1));
        self.pending_activation_active.set(false);
        self.pending_activation = None;
    }

    /// Defers a single-click activation (such as opening a link or seeking audio) across
    /// [`platform_double_click_interval`] so a native double-click cancels it before selecting the
    /// word.
    pub fn schedule_activation<V: 'static>(
        &mut self,
        cx: &mut Context<V>,
        activate: impl FnOnce(&mut V, &mut Context<V>) + 'static,
    ) {
        let delay = platform_double_click_interval();
        let generation = self.activation_generation.get().wrapping_add(1);
        self.activation_generation.set(generation);
        self.pending_activation_active.set(true);
        let current = self.activation_generation.clone();
        let active = self.pending_activation_active.clone();
        self.pending_activation = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            if current.get() != generation {
                return;
            }
            let _ = this.update(cx, |view, cx| {
                if current.get() == generation {
                    active.set(false);
                    activate(view, cx);
                }
            });
        }));
    }

    /// Starts a selection on mouse down. Returns `true` when the pointer hit visible selectable
    /// text.
    pub fn press(
        &mut self,
        position: Point<Pixels>,
        click_count: usize,
        extend: bool,
        window: &Window,
    ) -> bool {
        self.cancel_pending_activation();
        self.press_origin = Some(position);
        self.press_glyph = None;
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        let Some((painted_ix, caret)) = caret_at(&texts, position, false, window) else {
            self.state = SelectionState::Idle;
            self.granularity = DragGranularity::Char;
            return false;
        };
        let painted = &texts[painted_ix];
        if click_count >= 3 {
            let anchor = Caret {
                key: painted.key.clone(),
                byte: 0,
            };
            let head = Caret {
                key: painted.key.clone(),
                byte: painted.text.len(),
            };
            self.granularity = DragGranularity::Block {
                origin_key: painted.key.clone(),
            };
            self.state = SelectionState::Dragging {
                anchor,
                head,
                moved: true,
            };
            return true;
        }
        if click_count == 2 {
            let byte = glyph_byte_at(&painted.layout, position).unwrap_or(caret.byte);
            let range = word_range(
                painted.text.as_ref(),
                byte,
                &painted.code_ranges,
                &painted.pad_ranges,
            );
            let anchor = Caret {
                key: painted.key.clone(),
                byte: range.start,
            };
            let head = Caret {
                key: painted.key.clone(),
                byte: range.end,
            };
            self.granularity = DragGranularity::Word {
                origin_anchor: anchor.clone(),
                origin_head: head.clone(),
            };
            self.state = SelectionState::Dragging {
                anchor,
                head,
                moved: true,
            };
            return true;
        }
        self.granularity = DragGranularity::Char;
        if extend
            && let Some((existing_anchor, _)) = self.state.endpoints()
            && texts.iter().any(|p| p.key == existing_anchor.key)
        {
            let anchor = existing_anchor.clone();
            let moved = anchor != caret;
            self.state = SelectionState::Dragging {
                anchor,
                head: caret,
                moved,
            };
            return true;
        }
        self.press_glyph =
            glyph_byte_at(&painted.layout, position).map(|byte| (painted.key.clone(), byte));
        self.state = SelectionState::Dragging {
            anchor: caret.clone(),
            head: caret,
            moved: false,
        };
        true
    }

    /// Updates an active drag selection. Returns `true` when the selection visually changed.
    pub fn drag(&mut self, position: Point<Pixels>, window: &Window) -> bool {
        if !self.state.is_dragging() {
            return false;
        }
        self.cancel_pending_activation();
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        let Some((target_ix, target_caret)) = caret_at(&texts, position, true, window) else {
            return false;
        };
        let SelectionState::Dragging {
            anchor,
            head,
            moved,
        } = &mut self.state
        else {
            return false;
        };
        match &self.granularity {
            DragGranularity::Char => {
                let threshold_exceeded = self.press_origin.is_some_and(|origin| {
                    let dx = f32::from(position.x - origin.x);
                    let dy = f32::from(position.y - origin.y);
                    dx * dx + dy * dy >= DRAG_THRESHOLD_SQ
                });
                let moved_now = target_caret != *anchor || threshold_exceeded;
                if moved_now {
                    *moved = true;
                    self.press_glyph = None;
                }
                if *head != target_caret {
                    *head = target_caret;
                    return true;
                }
                false
            }
            DragGranularity::Word {
                origin_anchor,
                origin_head,
            } => {
                let target = &texts[target_ix];
                let byte = glyph_byte_at(&target.layout, position).unwrap_or(target_caret.byte);
                let range = word_range(
                    target.text.as_ref(),
                    byte,
                    &target.code_ranges,
                    &target.pad_ranges,
                );
                let word_start = Caret {
                    key: target.key.clone(),
                    byte: range.start,
                };
                let word_end = Caret {
                    key: target.key.clone(),
                    byte: range.end,
                };
                let (Some(target_ord), Some(orig_start_ord), Some(orig_end_ord)) = (
                    caret_order(&texts, &target_caret),
                    caret_order(&texts, origin_anchor),
                    caret_order(&texts, origin_head),
                ) else {
                    return false;
                };
                let (new_anchor, new_head) = if target_ord < orig_start_ord {
                    (origin_head.clone(), word_start)
                } else if target_ord > orig_end_ord {
                    (origin_anchor.clone(), word_end)
                } else {
                    (origin_anchor.clone(), origin_head.clone())
                };
                *moved = true;
                if *anchor != new_anchor || *head != new_head {
                    *anchor = new_anchor;
                    *head = new_head;
                    return true;
                }
                false
            }
            DragGranularity::Block { origin_key } => {
                let Some(origin_ix) = texts.iter().position(|p| p.key == *origin_key) else {
                    return false;
                };
                let (new_anchor, new_head) = if target_ix < origin_ix {
                    (
                        Caret {
                            key: texts[origin_ix].key.clone(),
                            byte: texts[origin_ix].text.len(),
                        },
                        Caret {
                            key: texts[target_ix].key.clone(),
                            byte: 0,
                        },
                    )
                } else {
                    (
                        Caret {
                            key: texts[origin_ix].key.clone(),
                            byte: 0,
                        },
                        Caret {
                            key: texts[target_ix].key.clone(),
                            byte: texts[target_ix].text.len(),
                        },
                    )
                };
                *moved = true;
                if *anchor != new_anchor || *head != new_head {
                    *anchor = new_anchor;
                    *head = new_head;
                    return true;
                }
                false
            }
        }
    }

    /// Finishes an active drag. Returns `true` when the gesture actually dragged or multi-clicked
    /// a selection (so click handlers on the same mouse-up should ignore the release).
    pub fn finish_drag(&mut self) -> bool {
        self.press_origin = None;
        self.granularity = DragGranularity::Char;
        match std::mem::take(&mut self.state) {
            SelectionState::Dragging {
                anchor,
                head,
                moved,
            } => {
                if moved {
                    self.press_glyph = None;
                }
                if anchor != head {
                    self.state = SelectionState::Selected { anchor, head };
                } else {
                    self.state = SelectionState::Idle;
                }
                moved
            }
            other => {
                self.state = other;
                false
            }
        }
    }

    /// Selects all painted text in document order. Returns `true` when non-empty text exists.
    pub fn select_all(&mut self) -> bool {
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        let first = texts.iter().find(|painted| !painted.text.is_empty());
        let last = texts.iter().rev().find(|painted| !painted.text.is_empty());
        let (Some(first), Some(last)) = (first, last) else {
            return false;
        };
        self.granularity = DragGranularity::Char;
        self.press_origin = None;
        self.press_glyph = None;
        self.cancel_pending_activation();
        self.state = SelectionState::Selected {
            anchor: Caret {
                key: first.key.clone(),
                byte: 0,
            },
            head: Caret {
                key: last.key.clone(),
                byte: last.text.len(),
            },
        };
        true
    }

    /// The selection's anchor and head, while there is one.
    pub fn endpoints(&self) -> Option<(&Caret, &Caret)> {
        self.state.endpoints()
    }

    /// Returns the currently selected text joined in document order, omitting synthetic pad ranges
    /// while preserving literal characters.
    pub fn selected_text(&self) -> Option<String> {
        let (anchor, head) = self.state.endpoints()?;
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        let (a, b) = (
            texts.iter().position(|painted| painted.key == anchor.key)?,
            texts.iter().position(|painted| painted.key == head.key)?,
        );
        let ((start, from), (end, to)) = if (a, anchor.byte) <= (b, head.byte) {
            ((a, anchor.byte), (b, head.byte))
        } else {
            ((b, head.byte), (a, anchor.byte))
        };
        let parts: Vec<String> = texts[start..=end]
            .iter()
            .enumerate()
            .filter_map(|(offset, painted)| {
                let text = painted.text.as_ref();
                let first = if offset == 0 {
                    clamp_char_boundary(text, from)
                } else {
                    0
                };
                let last = if start + offset == end {
                    clamp_char_boundary(text, to)
                } else {
                    text.len()
                };
                let cleaned = strip_byte_ranges(text, first..last.max(first), &painted.pad_ranges);
                (!cleaned.is_empty()).then_some(cleaned)
            })
            .collect();
        let joined = parts.join(self.separator);
        (!joined.is_empty()).then_some(joined)
    }

    /// Returns the painted element key and exact glyph byte under `position`, if directly over
    /// visible, unoccluded text.
    pub fn glyph_at(
        &self,
        position: Point<Pixels>,
        window: &Window,
    ) -> Option<(SharedString, usize)> {
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        for painted in texts.iter() {
            if painted.contains_visible(position, window)
                && let Some(byte) = glyph_byte_at(&painted.layout, position)
            {
                return Some((painted.key.clone(), byte));
            }
        }
        None
    }

    /// Consumes the pending single-click target and returns a link URL if both mouse-down and
    /// mouse-up landed inside the same visible link range.
    pub fn take_clicked_link(
        &mut self,
        position: Point<Pixels>,
        window: &Window,
    ) -> Option<SharedString> {
        let (down_key, down_byte) = self.press_glyph.take()?;
        let (up_key, up_byte) = self.glyph_at(position, window)?;
        if down_key != up_key {
            return None;
        }
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        let painted = texts.iter().find(|painted| painted.key == down_key)?;
        painted
            .links
            .iter()
            .find(|(range, _)| range.contains(&down_byte) && range.contains(&up_byte))
            .map(|(_, url)| url.clone())
    }

    fn selection_is_valid(&self) -> bool {
        let Some((anchor, head)) = self.state.endpoints() else {
            return false;
        };
        let texts_ref = self.current_painted();
        let texts = texts_ref.borrow();
        texts.iter().any(|painted| painted.key == anchor.key)
            && texts.iter().any(|painted| painted.key == head.key)
    }

    fn validate_selection(&mut self) {
        let texts = self.painted.borrow();
        let clamp = |caret: &mut Caret| -> bool {
            let Some(painted) = texts.iter().find(|painted| painted.key == caret.key) else {
                return false;
            };
            caret.byte = clamp_char_boundary(painted.text.as_ref(), caret.byte);
            true
        };
        let valid = match &mut self.state {
            SelectionState::Idle => true,
            SelectionState::Dragging { anchor, head, .. }
            | SelectionState::Selected { anchor, head } => clamp(anchor) && clamp(head),
        };
        if !valid {
            self.state = SelectionState::Idle;
            self.granularity = DragGranularity::Char;
        }
    }
}

/// Extracts `text[slice_range]` omitting any bytes covered by `excluded` ranges (assumed sorted).
pub fn strip_byte_ranges(
    text: &str,
    slice_range: Range<usize>,
    excluded: &[Range<usize>],
) -> String {
    let start = clamp_char_boundary(text, slice_range.start);
    let end = clamp_char_boundary(text, slice_range.end).max(start);
    if excluded.is_empty() {
        return text.get(start..end).unwrap_or_default().to_owned();
    }
    let mut out = String::with_capacity(end - start);
    let mut cursor = start;
    for pad in excluded {
        if pad.end <= cursor {
            continue;
        }
        if pad.start >= end {
            break;
        }
        let cut_start = clamp_char_boundary(text, pad.start.max(cursor));
        let cut_end = clamp_char_boundary(text, pad.end.min(end));
        if cut_start > cursor {
            out.push_str(&text[cursor..cut_start]);
        }
        cursor = cursor.max(cut_end);
    }
    if cursor < end {
        out.push_str(&text[cursor..end]);
    }
    out
}

/// Wraps a `StyledText` so inline code pills and selection highlights paint behind the glyphs,
/// the element registers its `TextLayout` for cross-element selection, and pointer hover shows
/// an I-beam cursor over text (or pointing hand over clickable link ranges).
pub fn element(
    key: SharedString,
    text: SharedString,
    styled: StyledText,
    selection: Option<&SelectionRender>,
    code: Option<CodeSpans>,
    links: Vec<(Range<usize>, SharedString)>,
) -> AnyElement {
    let layout = styled.layout().clone();
    let selection = selection.cloned();
    let (code_ranges, pad_ranges, code_pill) = match code {
        Some(code) => (code.ranges, code.pad_ranges, Some(code.pill)),
        None => (Vec::new(), Vec::new(), None),
    };
    let has_links = !links.is_empty();
    let has_selection = selection.is_some();
    div()
        .relative()
        .min_w_0()
        // Painted before `StyledText` so code pills and selection highlights sit behind glyphs.
        .child(
            canvas(
                move |bounds, window, _| {
                    has_selection.then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal))
                },
                move |_, hitbox, window, _| {
                    if let Some(pill) = code_pill
                        && !code_ranges.is_empty()
                    {
                        paint_code_pills(&layout, &code_ranges, pill, window);
                    }
                    if let Some(selection) = &selection {
                        let mut texts = selection.texts.borrow_mut();
                        paint_selection(
                            &texts,
                            &key,
                            &layout,
                            &selection.state,
                            crate::ui::theme::is_dark(window),
                            window,
                        );
                        let visible_bounds =
                            layout.bounds().intersect(&window.content_mask().bounds);
                        texts.push(Painted {
                            key: key.clone(),
                            text: text.clone(),
                            layout: layout.clone(),
                            visible_bounds,
                            hitbox: hitbox.clone(),
                            links: links.clone(),
                            code_ranges: code_ranges.clone(),
                            pad_ranges: pad_ranges.clone(),
                        });
                        if let Some(hitbox) = hitbox {
                            let dragging = selection.state.is_dragging();
                            let over_link = has_links
                                && !dragging
                                && hitbox.is_hovered(window)
                                && glyph_byte_at(&layout, window.mouse_position()).is_some_and(
                                    |byte| links.iter().any(|(range, _)| range.contains(&byte)),
                                );
                            window.set_cursor_style(
                                if over_link {
                                    CursorStyle::PointingHand
                                } else {
                                    CursorStyle::IBeam
                                },
                                &hitbox,
                            );
                            if has_links && !dragging {
                                let layout = layout.clone();
                                let links = links.clone();
                                window.on_mouse_event(
                                    move |event: &MouseMoveEvent, phase, window, _| {
                                        if phase == DispatchPhase::Bubble {
                                            let now_over = hitbox.is_hovered(window)
                                                && glyph_byte_at(&layout, event.position)
                                                    .is_some_and(|byte| {
                                                        links
                                                            .iter()
                                                            .any(|(range, _)| range.contains(&byte))
                                                    });
                                            if now_over != over_link {
                                                window.refresh();
                                            }
                                        }
                                    },
                                );
                            }
                        }
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
        .child(styled)
        .into_any_element()
}

/// Paints subtly rounded inline code pills behind each byte range in `code_ranges`.
pub fn paint_code_pills(
    layout: &TextLayout,
    code_ranges: &[Range<usize>],
    pill: CodePillStyle,
    window: &mut Window,
) {
    for rect in code_pill_rects(layout, code_ranges) {
        window.paint_quad(gpui::quad(
            rect,
            radius::clamped_quad_radii(radius::SM, rect.size),
            pill.background,
            px(1.),
            pill.border,
            gpui::BorderStyle::Solid,
        ));
    }
}

fn code_pill_rects(layout: &TextLayout, code_ranges: &[Range<usize>]) -> Vec<Bounds<Pixels>> {
    let lines = layout.line_layouts();
    if lines.is_empty() {
        return Vec::new();
    }
    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let mut rects = Vec::new();
    for range in code_ranges {
        if range.is_empty() {
            continue;
        }
        let mut line_top = bounds.top();
        let mut line_start_byte = 0usize;
        for line in &lines {
            let line_end_byte = line_start_byte + line.len();
            if range.end > line_start_byte && range.start < line_end_byte {
                let local_start = range.start.saturating_sub(line_start_byte).min(line.len());
                let local_end = range.end.saturating_sub(line_start_byte).min(line.len());
                if local_start < local_end {
                    let font_size = line.font_size();
                    let inset_y = ((line_height - font_size - px(3.)) * 0.5).max(px(1.));
                    for rect in crate::ui::input::range_rects_in_wrapped_line(
                        line,
                        point(bounds.left(), line_top),
                        line_height,
                        local_start..local_end,
                        false,
                    ) {
                        let height = (rect.size.height - inset_y * 2.).max(px(1.));
                        rects.push(Bounds::new(
                            point(rect.origin.x, rect.origin.y + inset_y),
                            size(rect.size.width, height),
                        ));
                    }
                }
            }
            line_top += line.size(line_height).height.max(line_height);
            line_start_byte = line_end_byte + 1;
        }
    }
    rects
}

/// Paints this element's share of the selection; elements painted earlier come first.
pub fn paint_selection(
    earlier: &[Painted],
    key: &SharedString,
    layout: &TextLayout,
    state: &SelectionState,
    dark: bool,
    window: &mut Window,
) {
    let Some((anchor, head)) = state.endpoints() else {
        return;
    };
    let seen = |caret: &Caret| earlier.iter().any(|painted| painted.key == caret.key);
    let len = layout.len();
    let range = match (anchor.key == *key, head.key == *key) {
        (true, true) => {
            let start = anchor.byte.min(head.byte).min(len);
            let end = anchor.byte.max(head.byte).min(len);
            start..end
        }
        (true, false) if seen(head) => 0..anchor.byte.min(len),
        (true, false) => anchor.byte.min(len)..len,
        (false, true) if seen(anchor) => 0..head.byte.min(len),
        (false, true) => head.byte.min(len)..len,
        (false, false) if seen(anchor) != seen(head) => 0..len,
        _ => return,
    };
    if range.is_empty() {
        return;
    }
    let color = selection_color(dark);
    for rect in layout_byte_rects(layout, range, true) {
        window.paint_quad(fill(rect, color));
    }
}

/// Computes visual line rects for a UTF-8 byte range in a laid-out `TextLayout`.
pub fn layout_byte_rects(
    layout: &TextLayout,
    range: Range<usize>,
    include_trailing_newline: bool,
) -> Vec<Bounds<Pixels>> {
    let lines = layout.line_layouts();
    if lines.is_empty() {
        return Vec::new();
    }
    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let mut rects = Vec::new();
    let mut line_top = bounds.top();
    let mut line_start_byte = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let line_end_byte = line_start_byte + line.len();
        if range.end >= line_start_byte && range.start <= line_end_byte {
            let local_start = range.start.saturating_sub(line_start_byte).min(line.len());
            let local_end = range.end.saturating_sub(line_start_byte).min(line.len());
            let covers_hard_break = include_trailing_newline
                && idx + 1 < lines.len()
                && range.start <= line_end_byte
                && range.end > line_end_byte;
            if local_start < local_end || covers_hard_break {
                rects.extend(crate::ui::input::range_rects_in_wrapped_line(
                    line,
                    point(bounds.left(), line_top),
                    line_height,
                    local_start..local_end,
                    covers_hard_break,
                ));
            }
        }
        line_top += line.size(line_height).height.max(line_height);
        line_start_byte = line_end_byte + 1;
    }
    rects
}

/// Hit-tests `position` against glyphs in `layout`, returning the UTF-8 byte index of the glyph
/// directly under the pointer or `None` when outside any glyph.
pub fn glyph_byte_at(layout: &TextLayout, position: Point<Pixels>) -> Option<usize> {
    let lines = layout.line_layouts();
    if lines.is_empty() {
        return None;
    }
    let bounds = layout.bounds();
    if !bounds.contains(&position) {
        return None;
    }
    let line_height = layout.line_height();
    let mut line_top = bounds.top();
    let mut line_start_byte = 0usize;
    for line in &lines {
        let line_h = line.size(line_height).height.max(line_height);
        let line_bottom = line_top + line_h;
        if position.y < line_bottom {
            let local = point(position.x - bounds.left(), position.y - line_top);
            let local_byte =
                crate::ui::input::glyph_index_in_wrapped_line(line, local, line_height)?;
            return Some(line_start_byte + local_byte);
        }
        line_top = line_bottom;
        line_start_byte += line.len() + 1;
    }
    None
}

/// Hit-tests `position` to the closest character boundary in `layout`.
pub fn closest_byte_at(layout: &TextLayout, position: Point<Pixels>, text_len: usize) -> usize {
    let lines = layout.line_layouts();
    if lines.is_empty() || text_len == 0 {
        return 0;
    }
    let bounds = layout.bounds();
    if position.y < bounds.top() {
        return 0;
    }
    let line_height = layout.line_height();
    let mut line_top = bounds.top();
    let mut line_start_byte = 0usize;
    for line in &lines {
        let line_h = line.size(line_height).height.max(line_height);
        let line_bottom = line_top + line_h;
        if position.y < line_bottom {
            let local = point(position.x - bounds.left(), position.y - line_top);
            let (local_byte, _) = crate::ui::input::hit_test_wrapped_line(line, local, line_height);
            return (line_start_byte + local_byte).min(text_len);
        }
        line_top = line_bottom;
        line_start_byte += line.len() + 1;
    }
    text_len
}

fn caret_at(
    texts: &[Painted],
    position: Point<Pixels>,
    nearest: bool,
    window: &Window,
) -> Option<(usize, Caret)> {
    let inside = texts
        .iter()
        .enumerate()
        .find(|(_, painted)| painted.contains_visible(position, window));
    let (index, painted) = inside.or_else(|| {
        nearest
            .then(|| {
                texts.iter().enumerate().min_by(|(_, a), (_, b)| {
                    let distance = |painted: &Painted| {
                        let bounds = painted.layout.bounds();
                        let y = f32::from(position.y);
                        let dy = if y < f32::from(bounds.top()) {
                            f32::from(bounds.top()) - y
                        } else {
                            (y - f32::from(bounds.bottom())).max(0.)
                        };
                        let x = f32::from(position.x);
                        let dx = if x < f32::from(bounds.left()) {
                            f32::from(bounds.left()) - x
                        } else {
                            (x - f32::from(bounds.right())).max(0.)
                        };
                        (dy, dx)
                    };
                    let (ay, ax) = distance(a);
                    let (by, bx) = distance(b);
                    ay.total_cmp(&by).then_with(|| ax.total_cmp(&bx))
                })
            })
            .flatten()
    })?;
    let byte = clamp_char_boundary(
        painted.text.as_ref(),
        closest_byte_at(&painted.layout, position, painted.text.len()),
    );
    Some((
        index,
        Caret {
            key: painted.key.clone(),
            byte,
        },
    ))
}

fn caret_order(texts: &[Painted], caret: &Caret) -> Option<(usize, usize)> {
    let index = texts.iter().position(|painted| painted.key == caret.key)?;
    Some((index, caret.byte))
}

fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut offset = byte.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn word_range(
    text: &str,
    byte: usize,
    code_ranges: &[Range<usize>],
    pad_ranges: &[Range<usize>],
) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let mut offset = clamp_char_boundary(text, byte);
    if let Some(pad) = pad_ranges
        .iter()
        .find(|pad| pad.start <= offset && offset < pad.end)
    {
        let is_leading = code_ranges.iter().any(|code| code.start == pad.start);
        if is_leading && pad.end < text.len() {
            offset = pad.end;
        } else if pad.start > 0 {
            offset = text[..pad.start]
                .char_indices()
                .next_back()
                .map_or(0, |(idx, _)| idx);
        }
    }
    text.split_word_bound_indices()
        .find(|(start, word)| {
            offset < start + word.len() || (offset == text.len() && start + word.len() == offset)
        })
        .map_or(offset..offset, |(start, word)| start..start + word.len())
}

#[cfg(test)]
mod tests {
    use gpui::{MouseButton, Render};

    use super::*;

    struct TestSelectableView {
        lines: Vec<String>,
        links: Vec<(Range<usize>, SharedString)>,
        activations: Vec<SharedString>,
        selection: TextSelection,
    }

    impl Render for TestSelectableView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.selection.prepare_render();
            let render = self.selection.render();
            div()
                .size_full()
                .flex()
                .flex_col()
                .p_2()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                        this.selection.press(
                            event.position,
                            event.click_count,
                            event.modifiers.shift,
                            window,
                        );
                        cx.notify();
                    }),
                )
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                    if event.pressed_button == Some(MouseButton::Left)
                        && this.selection.drag(event.position, window)
                    {
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                        let dragged = this.selection.finish_drag();
                        if !dragged
                            && let Some(url) =
                                this.selection.take_clicked_link(event.position, window)
                        {
                            this.selection.schedule_activation(cx, move |this, _| {
                                this.activations.push(url);
                            });
                        }
                        cx.notify();
                    }),
                )
                .children(self.lines.iter().enumerate().map(|(index, line)| {
                    let shared = SharedString::from(line.clone());
                    let links = if index == 0 {
                        self.links.clone()
                    } else {
                        Vec::new()
                    };
                    element(
                        SharedString::from(format!("line-{index}")),
                        shared.clone(),
                        StyledText::new(shared),
                        Some(&render),
                        None,
                        links,
                    )
                }))
                .child(self.selection.paint_boundary())
        }
    }

    #[test]
    fn platform_double_click_interval_converts_and_falls_back_cleanly() {
        assert_eq!(double_click_interval_from_ms(0), Duration::from_millis(500));
        assert_eq!(
            double_click_interval_from_ms(650),
            Duration::from_millis(650)
        );
        assert_eq!(
            double_click_interval_from_secs(0.0),
            Duration::from_millis(500)
        );
        assert_eq!(
            double_click_interval_from_secs(-0.5),
            Duration::from_millis(500)
        );
        assert_eq!(
            double_click_interval_from_secs(f64::NAN),
            Duration::from_millis(500)
        );
        assert_eq!(
            double_click_interval_from_secs(f64::INFINITY),
            Duration::from_millis(500)
        );
        assert_eq!(
            double_click_interval_from_secs(0.75),
            Duration::from_millis(750)
        );
        #[cfg(target_os = "macos")]
        assert!(!macos_double_click_interval().is_zero());
        #[cfg(target_os = "windows")]
        assert!(!windows_double_click_interval().is_zero());
    }

    #[gpui::test]
    fn empty_frame_clears_stale_painted_layouts_without_manual_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (view, cx) = cx.add_window_view(|_, _| TestSelectableView {
            lines: vec!["Previous reply text".into()],
            links: Vec::new(),
            activations: Vec::new(),
            selection: TextSelection::new(),
        });
        cx.simulate_resize(size(px(400.), px(240.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let text_center = view.read_with(cx, |view, _| {
            view.selection.current_painted().borrow()[0]
                .layout
                .bounds()
                .center()
        });

        // Transition to an empty frame without calling `reset()`.
        view.update(cx, |view, cx| {
            view.lines.clear();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.simulate_mouse_down(text_center, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(text_center, MouseButton::Left, gpui::Modifiers::none());
        view.update(cx, |view, _| {
            assert!(!view.selection.select_all());
            assert_eq!(view.selection.selected_text(), None);
        });
    }

    #[gpui::test]
    fn dragging_below_bottom_left_of_final_block_selects_through_end_of_line(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (view, cx) = cx.add_window_view(|_, _| TestSelectableView {
            lines: vec!["Alpha beta gamma".into(), "Delta epsilon zeta".into()],
            links: Vec::new(),
            activations: Vec::new(),
            selection: TextSelection::new(),
        });
        cx.simulate_resize(size(px(400.), px(240.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let (first_bounds, last_bounds) = view.read_with(cx, |view, _| {
            let painted = view.selection.current_painted();
            let painted = painted.borrow();
            (painted[0].layout.bounds(), painted[1].layout.bounds())
        });

        let drag_start = point(first_bounds.left() + px(1.), first_bounds.center().y);
        let below_bottom_left = point(last_bounds.left() + px(1.), last_bounds.bottom() + px(30.));
        cx.simulate_mouse_down(drag_start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            below_bottom_left,
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            below_bottom_left,
            MouseButton::Left,
            gpui::Modifiers::none(),
        );

        view.read_with(cx, |view, _| {
            assert_eq!(
                view.selection.selected_text().as_deref(),
                Some("Alpha beta gamma\nDelta epsilon zeta")
            );
        });
    }

    #[gpui::test]
    fn double_click_within_platform_interval_cancels_activation_while_single_click_activates(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let line = "Read release guide now";
        let link_start = line.find("release guide").unwrap();
        let link_end = link_start + "release guide".len();
        let (view, cx) = cx.add_window_view(|_, _| TestSelectableView {
            lines: vec![line.into()],
            links: vec![(
                link_start..link_end,
                SharedString::from("https://anarlog.so"),
            )],
            activations: Vec::new(),
            selection: TextSelection::new(),
        });
        cx.simulate_resize(size(px(400.), px(240.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let word_pt = view.read_with(cx, |view, _| {
            let painted = view.selection.current_painted();
            let painted = painted.borrow();
            layout_byte_rects(
                &painted[0].layout,
                link_start..link_start + "release".len(),
                false,
            )[0]
            .center()
        });

        // A second press near the end of the platform interval (e.g. 460 ms into a 500 ms window)
        // must still cancel activation and select the word instead of activating prematurely.
        let interval = platform_double_click_interval();
        cx.simulate_event(gpui::MouseDownEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.simulate_event(gpui::MouseUpEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
        });
        cx.executor()
            .advance_clock(interval.saturating_sub(Duration::from_millis(40)));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.activations.is_empty()));

        cx.simulate_event(gpui::MouseDownEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: word_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
        });
        cx.executor().advance_clock(interval);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.activations.is_empty());
            assert_eq!(view.selection.selected_text().as_deref(), Some("release"));
        });

        // An isolated single click still activates once the platform interval elapses.
        cx.simulate_mouse_down(word_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(word_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.executor()
            .advance_clock(interval.saturating_sub(Duration::from_millis(1)));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.activations.is_empty()));

        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.activations,
                vec![SharedString::from("https://anarlog.so")]
            );
        });
    }
}
