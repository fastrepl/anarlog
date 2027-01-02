use std::{
    cell::RefCell,
    collections::HashMap,
    ops::Range,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{
    AnyWindowHandle, App, AvailableSpace, Bounds, ClipboardItem, ContentMask, Context,
    DispatchPhase, Element, ElementId, ElementInputHandler, Entity, EntityId, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, Global, GlobalElementId, InspectorElementId,
    KeyDownEvent, LayoutId, MouseButton, MouseMoveEvent, Pixels, Point, Role, ScrollEvent,
    ShapedLine, SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle,
    WeakEntity, Window, WrappedLine, WrappedLineLayout, WrappedRow, accesskit, canvas, div, fill,
    point, prelude::*, px, relative, rgb, size,
};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    caret::Caret,
    text::TextBuffer,
    theme::{is_dark, radius, text_selection, theme},
    wrapped_text::wrapped_text,
};

/// A finished dictation for the field it was dictated into, or without text, the question
/// whether that field takes dictation. Only the focused field itself takes it, and only while it
/// is editable, not secret, and its window takes input.
#[derive(Clone, gpui::Action)]
#[action(namespace = dictation, no_json, no_register)]
pub struct TypeDictation {
    pub text: Option<String>,
    pub taken: Arc<AtomicBool>,
}

impl PartialEq for TypeDictation {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && Arc::ptr_eq(&self.taken, &other.taken)
    }
}

impl TypeDictation {
    pub fn send(
        text: Option<String>,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let action = Self {
            text,
            taken: Arc::default(),
        };
        focus.dispatch_action(&action, window, cx);
        action.taken.load(Ordering::SeqCst)
    }

    pub fn takes(focus: &FocusHandle, window: &Window, cx: &App) -> bool {
        focus.is_focused(window) && !crate::ui::a11y::is_window_input_blocked(window, cx)
    }
}

#[derive(Clone, Debug)]
pub enum InputEvent {
    Changed,
    Submitted,
    Rejected,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TitleToEditorAction {
    FocusStart,
    FocusPixelWidth(Pixels),
    TransferContent(String),
}

type EditorBridgeHandler = Rc<dyn Fn(TitleToEditorAction, &mut Window, &mut App) -> bool>;

#[derive(Default)]
struct WindowTitleEditorPair {
    title: Option<WeakEntity<TextInput>>,
    editor: Option<(EntityId, EditorBridgeHandler)>,
}

#[derive(Default)]
struct TitleEditorBridge {
    windows: HashMap<AnyWindowHandle, WindowTitleEditorPair>,
}

impl Global for TitleEditorBridge {}

fn register_title_bridge(window: &Window, title: WeakEntity<TextInput>, cx: &mut App) {
    let handle = window.window_handle();
    if !cx.has_global::<TitleEditorBridge>() {
        cx.set_global(TitleEditorBridge::default());
    }
    cx.global_mut::<TitleEditorBridge>()
        .windows
        .entry(handle)
        .or_default()
        .title = Some(title);
}

pub fn register_editor_bridge(
    window: &Window,
    editor_id: EntityId,
    handler: EditorBridgeHandler,
    cx: &mut App,
) {
    let handle = window.window_handle();
    if !cx.has_global::<TitleEditorBridge>() {
        cx.set_global(TitleEditorBridge::default());
    }
    cx.global_mut::<TitleEditorBridge>()
        .windows
        .entry(handle)
        .or_default()
        .editor = Some((editor_id, handler));
}

pub fn has_registered_editor_bridge(window: &Window, cx: &App) -> bool {
    cx.try_global::<TitleEditorBridge>()
        .and_then(|bridge| bridge.windows.get(&window.window_handle()))
        .is_some_and(|pair| pair.editor.is_some())
}

fn dispatch_title_to_editor(
    window: &mut Window,
    action: TitleToEditorAction,
    cx: &mut App,
) -> bool {
    let handler = cx
        .try_global::<TitleEditorBridge>()
        .and_then(|bridge| bridge.windows.get(&window.window_handle()))
        .and_then(|pair| pair.editor.as_ref().map(|(_, handler)| handler.clone()));
    if let Some(handler) = handler {
        handler(action, window, cx)
    } else {
        false
    }
}

pub fn focus_editor_at_start(window: &mut Window, cx: &mut App) -> bool {
    dispatch_title_to_editor(window, TitleToEditorAction::FocusStart, cx)
}

pub fn focus_title_at_end(window: &mut Window, cx: &mut App) -> bool {
    let title = cx
        .try_global::<TitleEditorBridge>()
        .and_then(|bridge| bridge.windows.get(&window.window_handle()))
        .and_then(|pair| pair.title.as_ref())
        .and_then(WeakEntity::upgrade);
    if let Some(title) = title {
        title.update(cx, |this, cx| this.focus_at_end(window, cx));
        true
    } else {
        false
    }
}

pub fn focus_title_at_pixel_width(pixel_width: Pixels, window: &mut Window, cx: &mut App) -> bool {
    let title = cx
        .try_global::<TitleEditorBridge>()
        .and_then(|bridge| bridge.windows.get(&window.window_handle()))
        .and_then(|pair| pair.title.as_ref())
        .and_then(WeakEntity::upgrade);
    if let Some(title) = title {
        title.update(cx, |this, cx| {
            this.focus_at_pixel_width(pixel_width, window, cx)
        });
        true
    } else {
        false
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VisualRow {
    pub row_ix: usize,
    row: WrappedRow,
}

impl std::ops::Deref for VisualRow {
    type Target = WrappedRow;

    fn deref(&self) -> &WrappedRow {
        &self.row
    }
}

pub(crate) fn wrapped_visual_rows(layout: &WrappedLineLayout) -> Vec<VisualRow> {
    layout
        .rows()
        .into_iter()
        .enumerate()
        .map(|(row_ix, row)| VisualRow { row_ix, row })
        .collect()
}

pub(crate) fn visual_row_x(
    layout: &WrappedLineLayout,
    row: &VisualRow,
    local_byte: usize,
) -> Pixels {
    layout.x_for_index_in_row(row, local_byte).max(px(0.))
}

pub(crate) struct LineXLookup {
    xs: Vec<Pixels>,
    width: Pixels,
}

impl LineXLookup {
    pub(crate) fn new(layout: &gpui::LineLayout) -> Self {
        let len = layout.len;
        let mut xs = vec![layout.width; len + 1];
        let mut filled = 0usize;
        'runs: for run in &layout.runs {
            for glyph in &run.glyphs {
                let end = glyph.index.min(len);
                if filled <= end {
                    xs[filled..=end].fill(glyph.position.x);
                    filled = end + 1;
                    if filled > len {
                        break 'runs;
                    }
                }
            }
        }
        Self {
            xs,
            width: layout.width,
        }
    }

    pub(crate) fn x_for_index(&self, index: usize) -> Pixels {
        self.xs.get(index).copied().unwrap_or(self.width)
    }

    pub(crate) fn visual_row_x(&self, row: &VisualRow, local_byte: usize) -> Pixels {
        if local_byte <= row.bytes.start {
            px(0.)
        } else if local_byte >= row.bytes.end {
            (row.x.end - row.x.start).max(px(0.))
        } else {
            (self.x_for_index(local_byte) - row.x.start).max(px(0.))
        }
    }
}

pub(crate) fn editable_visual_rows(layout: &WrappedLineLayout, len: usize) -> Vec<VisualRow> {
    let mut rows = wrapped_visual_rows(layout);
    rows.retain(|row| row.row_ix == 0 || row.bytes.start < len);
    if let Some(last) = rows.last_mut().filter(|row| row.bytes.end > len) {
        last.bytes.end = len;
        last.end_x = layout.unwrapped_layout.x_for_index(len);
    }
    rows
}

pub(crate) fn visual_row_for_index(rows: &[VisualRow], local_byte: usize, wrap_end: bool) -> usize {
    if rows.is_empty() {
        return 0;
    }
    if wrap_end {
        rows.iter()
            .position(|row| local_byte <= row.bytes.end)
            .unwrap_or(rows.len() - 1)
    } else {
        rows.iter()
            .rposition(|row| row.bytes.start <= local_byte)
            .unwrap_or(0)
    }
}

pub(crate) fn hit_test_visual_row(
    layout: &WrappedLineLayout,
    row: &VisualRow,
    row_count: usize,
    local_x: Pixels,
) -> (usize, bool) {
    let index = layout.closest_index_in_row(row, local_x);
    let is_soft_wrap = row.row_ix + 1 < row_count && index == row.bytes.end;
    (index, is_soft_wrap)
}

pub(crate) fn hit_test_wrapped_line(
    layout: &WrappedLineLayout,
    local: Point<Pixels>,
    line_height: Pixels,
) -> (usize, bool) {
    let rows = wrapped_visual_rows(layout);
    let row_ix = if line_height <= px(0.) || local.y < px(0.) {
        0
    } else {
        ((local.y / line_height).floor() as usize).min(rows.len().saturating_sub(1))
    };
    hit_test_visual_row(layout, &rows[row_ix], rows.len(), local.x)
}

pub(crate) fn glyph_index_in_wrapped_line(
    layout: &WrappedLineLayout,
    local: Point<Pixels>,
    line_height: Pixels,
) -> Option<usize> {
    if local.x < px(0.) || local.y < px(0.) || line_height <= px(0.) {
        return None;
    }
    let rows = wrapped_visual_rows(layout);
    let row_ix = (local.y / line_height).floor() as usize;
    let row = rows.get(row_ix)?;
    let unwrapped_x = row.x.start + local.x;
    if unwrapped_x >= row.x.end {
        return None;
    }
    let index = layout.unwrapped_layout.index_for_x(unwrapped_x)?;
    (row.bytes.start..row.bytes.end)
        .contains(&index)
        .then_some(index)
}

pub(crate) fn position_in_wrapped_line(
    layout: &WrappedLineLayout,
    local_byte: usize,
    line_height: Pixels,
    wrap_end: bool,
) -> Point<Pixels> {
    let rows = wrapped_visual_rows(layout);
    let row_ix = visual_row_for_index(&rows, local_byte, wrap_end);
    let row = &rows[row_ix];
    point(
        visual_row_x(layout, row, local_byte),
        line_height * row.row_ix as f32,
    )
}

pub(crate) fn range_rects_in_wrapped_line(
    layout: &WrappedLineLayout,
    origin: Point<Pixels>,
    line_height: Pixels,
    range: Range<usize>,
    include_trailing_newline_sliver: bool,
) -> Vec<Bounds<Pixels>> {
    let rows = wrapped_visual_rows(layout);
    let last_ix = rows.len().saturating_sub(1);
    let mut rects = Vec::new();
    for row in &rows {
        let from = range.start.max(row.bytes.start);
        let to = range.end.min(row.bytes.end);
        let sliver =
            include_trailing_newline_sliver && row.row_ix == last_ix && to == row.bytes.end;
        if from > to || (from == to && !sliver) {
            continue;
        }
        let mut spans = layout.x_ranges_in_row(row, from..to);
        if spans.is_empty() {
            let x = visual_row_x(layout, row, to);
            spans.push(x..x);
        }
        for span in spans {
            let width = (span.end - span.start).max(if sliver { px(4.) } else { px(0.) });
            if width <= px(0.) {
                continue;
            }
            rects.push(Bounds::new(
                point(
                    origin.x + span.start,
                    origin.y + line_height * row.row_ix as f32,
                ),
                size(width, line_height),
            ));
        }
    }
    rects
}

#[derive(Clone, Debug)]
pub(crate) struct A11yRunSpan {
    pub id: accesskit::NodeId,
    pub byte_start: usize,
    pub char_lengths: Vec<usize>,
    pub soft_wrap_end: bool,
}

pub(crate) fn resolve_a11y_position_with_affinity(
    spans: &[A11yRunSpan],
    position: accesskit::TextPosition,
) -> Option<(usize, bool)> {
    let span = spans.iter().find(|span| span.id == position.node)?;
    let count = position.character_index.min(span.char_lengths.len());
    let delta: usize = span.char_lengths.iter().take(count).sum();
    let wrap_end = span.soft_wrap_end && count == span.char_lengths.len();
    Some((span.byte_start + delta, wrap_end))
}

#[cfg(test)]
pub(crate) fn resolve_a11y_position(
    spans: &[A11yRunSpan],
    position: accesskit::TextPosition,
) -> Option<usize> {
    resolve_a11y_position_with_affinity(spans, position).map(|(byte, _)| byte)
}

pub(crate) fn to_accesskit_rect(bounds: Bounds<Pixels>, scale: f32) -> accesskit::Rect {
    accesskit::Rect {
        x0: (f32::from(bounds.origin.x) * scale) as f64,
        y0: (f32::from(bounds.origin.y) * scale) as f64,
        x1: (f32::from(bounds.origin.x + bounds.size.width) * scale) as f64,
        y1: (f32::from(bounds.origin.y + bounds.size.height) * scale) as f64,
    }
}

#[derive(Default)]
struct A11yInputLayout {
    scale: f32,
    line_height: Pixels,
    showing_placeholder: bool,
    single_line: Option<(Bounds<Pixels>, ShapedLine)>,
    multiline: Vec<(Range<usize>, Point<Pixels>, Arc<WrappedLineLayout>)>,
    fallback_origin: Option<Point<Pixels>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DragMode {
    #[default]
    Character,
    Word(usize, usize),
    Line(usize, usize),
}

fn horizontal_scroll(scroll: Pixels, cursor: Pixels, text_width: Pixels, width: Pixels) -> Pixels {
    scroll
        .min(cursor)
        .max(cursor - width)
        .clamp(px(0.), (text_width - width).max(px(0.)))
}

#[derive(Clone, Debug, PartialEq)]
pub struct TitleDate {
    pub title: SharedString,
    pub date: SharedString,
}

impl TitleDate {
    pub fn suffix(&self, text: &str) -> Option<String> {
        (text == self.title.as_ref()).then(|| format!(" — {}", self.date.replace(' ', "\u{a0}")))
    }
}

pub struct TextInput {
    pub buffer: TextBuffer,
    focus: FocusHandle,
    layout: Option<(Bounds<Pixels>, ShapedLine)>,
    ellipsized: Option<ShapedLine>,
    placeholder: String,
    wrap_placeholder: bool,
    label: Option<SharedString>,
    title_date: Option<TitleDate>,
    scroll: Pixels,
    multiline: bool,
    secret: bool,
    inline: bool,
    breadcrumb: bool,
    editor_keys: bool,
    muted: bool,
    read_only: bool,
    text_size: Pixels,
    rows: Vec<(Range<usize>, Point<Pixels>, WrappedLine)>,
    line_height: Pixels,
    min_rows: usize,
    max_rows: Option<usize>,
    fill: bool,
    paragraph_gap: Pixels,
    scroll_y: Pixels,
    content_height: Pixels,
    viewport_height: Pixels,
    viewport_bounds: Option<Bounds<Pixels>>,
    reveal: bool,
    dragging: bool,
    drag_mode: DragMode,
    drag_position: Option<Point<Pixels>>,
    drag_scroll: Option<gpui::Task<()>>,
    wrap_end: bool,
    preferred_x: Option<Pixels>,
    caret: Option<Entity<Caret>>,
    a11y_layout: Rc<RefCell<A11yInputLayout>>,
    a11y_runs: Rc<RefCell<Vec<A11yRunSpan>>>,
}

impl EventEmitter<InputEvent> for TextInput {}

impl TextInput {
    pub fn new(placeholder: impl Into<String>, cx: &mut Context<Self>) -> Self {
        Self {
            buffer: TextBuffer::default(),
            focus: cx.focus_handle(),
            layout: None,
            ellipsized: None,
            placeholder: placeholder.into(),
            wrap_placeholder: false,
            label: None,
            title_date: None,
            scroll: px(0.),
            multiline: false,
            secret: false,
            inline: false,
            breadcrumb: false,
            editor_keys: false,
            muted: false,
            read_only: false,
            text_size: px(14.),
            rows: Vec::new(),
            line_height: px(20.),
            min_rows: 1,
            max_rows: None,
            fill: false,
            paragraph_gap: px(0.),
            scroll_y: px(0.),
            content_height: px(0.),
            viewport_height: px(0.),
            viewport_bounds: None,
            reveal: false,
            dragging: false,
            drag_mode: DragMode::Character,
            drag_position: None,
            drag_scroll: None,
            wrap_end: false,
            preferred_x: None,
            caret: None,
            a11y_layout: Rc::new(RefCell::new(A11yInputLayout::default())),
            a11y_runs: Rc::new(RefCell::new(Vec::new())),
        }
    }

    pub fn multiline(mut self) -> Self {
        self.multiline = true;
        self
    }

    pub fn rows(mut self, min: usize, max: Option<usize>) -> Self {
        self.min_rows = min.max(1);
        self.max_rows = max.map(|max| max.max(self.min_rows));
        self
    }

    pub fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    pub fn paragraph_gap(mut self, gap: Pixels) -> Self {
        self.paragraph_gap = gap;
        self
    }

    pub fn secret(mut self) -> Self {
        self.secret = true;
        self.buffer.disable_history();
        self
    }

    pub fn inline(mut self) -> Self {
        self.inline = true;
        self
    }

    pub fn wrap_placeholder(mut self) -> Self {
        self.wrap_placeholder = true;
        self
    }

    fn shows_wrapped_placeholder(&self) -> bool {
        self.wrap_placeholder && self.buffer.text.is_empty()
    }

    pub fn breadcrumb(mut self) -> Self {
        self.breadcrumb = true;
        self.editor_keys = true;
        self
    }

    pub fn set_editor_keys(&mut self, editor_keys: bool) {
        self.editor_keys = self.breadcrumb && editor_keys;
    }

    pub fn set_title_date(&mut self, title_date: Option<TitleDate>) {
        self.title_date = title_date;
    }

    pub fn muted(mut self) -> Self {
        self.muted = true;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
    }

    pub fn set_label(&mut self, label: impl Into<SharedString>) {
        self.label = Some(label.into());
    }

    pub fn text_size(mut self, size: Pixels) -> Self {
        self.text_size = size;
        self
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.read_only = read_only;
        cx.notify();
    }

    pub fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.secret && !text.is_ascii() {
            self.changed(false, cx);
            return;
        }
        self.buffer = TextBuffer::new(text);
        if self.secret {
            self.buffer.disable_history();
        }
        self.scroll = px(0.);
        self.scroll_y = px(0.);
        self.layout = None;
        self.rows.clear();
        self.dragging = false;
        self.drag_mode = DragMode::Character;
        self.wrap_end = false;
        self.preferred_x = None;
        self.reset_caret(cx);
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.buffer.anchor = 0;
        self.buffer.cursor = self.buffer.text.len();
        self.wrap_end = false;
        self.preferred_x = None;
        self.reset_caret(cx);
        cx.notify();
    }

    pub fn focus_at_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.buffer.text.len();
        self.buffer.move_to(end, false);
        self.wrap_end = false;
        self.preferred_x = None;
        self.reveal = true;
        self.focus.focus(window, cx);
        self.reset_caret(cx);
        cx.notify();
    }

    pub fn focus_at_pixel_width(
        &mut self,
        pixel_width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = if self.buffer.text.is_empty() {
            0
        } else if self.multiline
            && let Some((range, _, line)) = self.rows.last()
        {
            let rows = editable_visual_rows(line, range.len());
            let (index, _) =
                hit_test_visual_row(line, &rows[rows.len() - 1], rows.len(), pixel_width);
            (range.start + index).min(self.buffer.text.len())
        } else if let Some((_, line)) = &self.layout {
            line.closest_index_for_x(pixel_width.max(px(0.)))
                .min(self.buffer.text.len())
        } else {
            let run = TextRun {
                len: self.buffer.text.len(),
                font: self.line_font(window),
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                self.buffer.text.clone().into(),
                self.text_size,
                &[run],
                None,
            );
            line.closest_index_for_x(pixel_width.max(px(0.)))
                .min(self.buffer.text.len())
        };
        self.buffer.move_to(index, false);
        self.wrap_end = false;
        self.preferred_x = None;
        self.reveal = true;
        self.focus.focus(window, cx);
        self.reset_caret(cx);
        cx.notify();
    }

    fn line_font(&self, window: &Window) -> gpui::Font {
        let mut font = window.text_style().font();
        if self.breadcrumb {
            font.weight = gpui::FontWeight::SEMIBOLD;
        }
        font
    }

    pub fn cursor_pixel_x(&self) -> Pixels {
        if self.buffer.text.is_empty() {
            return px(0.);
        }
        if self.multiline {
            if let Some(pos) = self.position_for_with_affinity(self.buffer.cursor, self.wrap_end)
                && let Some(bounds) = self.viewport_bounds
            {
                return (pos.x - bounds.left()).max(px(0.));
            }
            return px(0.);
        }
        self.layout
            .as_ref()
            .map(|(_, line)| line.x_for_index(self.buffer.cursor))
            .unwrap_or(px(0.))
    }

    fn reset_caret(&self, cx: &mut App) {
        if let Some(caret) = &self.caret {
            Caret::reset_entity(caret, cx);
        }
    }

    fn replace_text(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let accepted = (!self.secret || text.is_ascii())
            && if self.multiline && !self.breadcrumb {
                self.buffer.replace_mode(range, text, None, true)
            } else {
                self.buffer.replace(range, text, None)
            };
        self.changed(accepted, cx);
        accepted
    }

    fn changed(&mut self, accepted: bool, cx: &mut Context<Self>) {
        self.wrap_end = false;
        self.preferred_x = None;
        self.reset_caret(cx);
        self.reveal = true;
        cx.emit(if accepted {
            InputEvent::Changed
        } else {
            InputEvent::Rejected
        });
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.marked.is_some() || event.prefer_character_input {
            return;
        }
        self.buffer.unmark();
        let modifiers = event.keystroke.modifiers;
        let plain = !modifiers.shift && !modifiers.control && !modifiers.alt && !modifiers.platform;
        if self.editor_keys && plain {
            match event.keystroke.key.as_str() {
                "tab" if dispatch_title_to_editor(window, TitleToEditorAction::FocusStart, cx) => {
                    cx.stop_propagation();
                    return;
                }
                "up" if has_registered_editor_bridge(window, cx)
                    && self.vertical_target(true).is_none() =>
                {
                    cx.stop_propagation();
                    return;
                }
                "down"
                    if has_registered_editor_bridge(window, cx)
                        && self.vertical_target(false).is_none() =>
                {
                    let pixel_x = self.cursor_pixel_x();
                    if dispatch_title_to_editor(
                        window,
                        TitleToEditorAction::FocusPixelWidth(pixel_x),
                        cx,
                    ) {
                        cx.stop_propagation();
                        return;
                    }
                }
                "right"
                    if self.buffer.selection().is_empty()
                        && self.buffer.cursor == self.buffer.text.len()
                        && dispatch_title_to_editor(
                            window,
                            TitleToEditorAction::FocusStart,
                            cx,
                        ) =>
                {
                    cx.stop_propagation();
                    return;
                }
                "enter" if has_registered_editor_bridge(window, cx) => {
                    let sel = self.buffer.selection();
                    let after = self.buffer.text[sel.end..].to_owned();
                    if !after.is_empty() && !self.read_only {
                        if dispatch_title_to_editor(
                            window,
                            TitleToEditorAction::TransferContent(after),
                            cx,
                        ) {
                            let start_utf16 = self.buffer.utf16(sel.start);
                            let end_utf16 = self.buffer.utf16(self.buffer.text.len());
                            self.buffer.replace(Some(start_utf16..end_utf16), "", None);
                            cx.emit(InputEvent::Changed);
                            cx.notify();
                            dispatch_title_to_editor(window, TitleToEditorAction::FocusStart, cx);
                        }
                    } else {
                        dispatch_title_to_editor(window, TitleToEditorAction::FocusStart, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        let word = if cfg!(target_os = "macos") {
            modifiers.alt
        } else {
            modifiers.control
        };
        let line = cfg!(target_os = "macos") && modifiers.platform;
        let keep_preferred_x =
            self.multiline && matches!(event.keystroke.key.as_str(), "up" | "down") && !line;
        if !keep_preferred_x {
            self.preferred_x = None;
        }
        match event.keystroke.key.as_str() {
            "enter" if self.multiline && !self.breadcrumb && !modifiers.secondary(cx) => {
                self.replace_text_in_range(None, "\n", window, cx)
            }
            "enter" => cx.emit(InputEvent::Submitted),
            "z" if modifiers.secondary(cx) => {
                let changed = !self.read_only
                    && if modifiers.shift {
                        self.buffer.redo()
                    } else {
                        self.buffer.undo()
                    };
                if changed {
                    self.changed(true, cx);
                }
            }
            "y" if modifiers.secondary(cx) && !cfg!(target_os = "macos") => {
                if !self.read_only && self.buffer.redo() {
                    self.changed(true, cx);
                }
            }
            "a" if modifiers.secondary(cx) => {
                self.buffer.anchor = 0;
                self.buffer.cursor = self.buffer.text.len();
                self.wrap_end = false;
            }
            "c" | "x" if modifiers.secondary(cx) => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    self.buffer.text[self.buffer.selection()].into(),
                ));
                if event.keystroke.key == "x" {
                    self.replace_text_in_range(None, "", window, cx);
                }
            }
            "v" if modifiers.secondary(cx) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.replace_text_in_range(None, &text, window, cx);
                }
            }
            "left" => {
                if line && self.multiline {
                    let (target, wrap_end) = self.visual_line_boundary(false);
                    self.buffer.move_to(target, modifiers.shift);
                    self.wrap_end = wrap_end;
                } else {
                    self.buffer.move_to(
                        if line {
                            self.buffer.line_start()
                        } else if word {
                            self.buffer.previous_word()
                        } else if !modifiers.shift && !self.buffer.selection().is_empty() {
                            self.buffer.selection().start
                        } else {
                            self.buffer.previous()
                        },
                        modifiers.shift,
                    );
                    self.wrap_end = false;
                }
            }
            "right" => {
                if line && self.multiline {
                    let (target, wrap_end) = self.visual_line_boundary(true);
                    self.buffer.move_to(target, modifiers.shift);
                    self.wrap_end = wrap_end;
                } else {
                    self.buffer.move_to(
                        if line {
                            self.buffer.line_end()
                        } else if word {
                            self.buffer.next_word()
                        } else if !modifiers.shift && !self.buffer.selection().is_empty() {
                            self.buffer.selection().end
                        } else {
                            self.buffer.next()
                        },
                        modifiers.shift,
                    );
                    self.wrap_end = false;
                }
            }
            "home" => {
                if self.multiline && !modifiers.secondary(cx) {
                    let (target, wrap_end) = self.visual_line_boundary(false);
                    self.buffer.move_to(target, modifiers.shift);
                    self.wrap_end = wrap_end;
                } else {
                    self.buffer.move_to(0, modifiers.shift);
                    self.wrap_end = false;
                }
            }
            "end" => {
                if self.multiline && !modifiers.secondary(cx) {
                    let (target, wrap_end) = self.visual_line_boundary(true);
                    self.buffer.move_to(target, modifiers.shift);
                    self.wrap_end = wrap_end;
                } else {
                    self.buffer.move_to(self.buffer.text.len(), modifiers.shift);
                    self.wrap_end = false;
                }
            }
            "up" | "down" if self.multiline => {
                if line {
                    self.buffer.move_to(
                        if event.keystroke.key == "up" {
                            0
                        } else {
                            self.buffer.text.len()
                        },
                        modifiers.shift,
                    );
                    self.wrap_end = false;
                    self.reveal = true;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let up = event.keystroke.key == "up";
                let (target, wrap_end) = self
                    .vertical_target(up)
                    .unwrap_or_else(|| (self.logical_vertical_target(up), false));
                self.buffer.move_to(target, modifiers.shift);
                self.wrap_end = wrap_end;
            }
            "backspace" | "delete" => {
                let mut range = self.buffer.selection();
                if range.is_empty() {
                    if event.keystroke.key == "backspace" {
                        range.start = if line {
                            self.buffer.line_start()
                        } else if word {
                            self.buffer.previous_word()
                        } else {
                            self.buffer.previous()
                        };
                    } else {
                        range.end = if line {
                            self.buffer.line_end()
                        } else if word {
                            self.buffer.next_word()
                        } else {
                            self.buffer.next()
                        };
                    }
                }
                self.replace_text_in_range(
                    Some(self.buffer.utf16(range.start)..self.buffer.utf16(range.end)),
                    "",
                    window,
                    cx,
                );
            }
            _ => return,
        }
        self.reset_caret(cx);
        self.reveal = true;
        cx.stop_propagation();
        cx.notify();
    }

    fn stop_drag(&mut self) {
        self.dragging = false;
        self.drag_position = None;
        self.drag_scroll = None;
    }

    fn apply_drag_hit(&mut self, byte: usize, wrap_end: bool, cx: &mut Context<Self>) {
        match self.drag_mode {
            DragMode::Character => {
                self.buffer.move_to(byte, true);
                self.wrap_end = wrap_end;
            }
            DragMode::Word(w_start, w_end) => {
                let target = self.buffer.word_range(byte);
                if target.start < w_start {
                    self.buffer.anchor = w_end;
                    self.buffer.cursor = target.start;
                } else {
                    self.buffer.anchor = w_start;
                    self.buffer.cursor = target.end;
                }
                self.wrap_end = false;
            }
            DragMode::Line(l_start, l_end) => {
                let target_start = self.buffer.text[..byte].rfind('\n').map_or(0, |i| i + 1);
                let target_end = self.buffer.text[byte..]
                    .find('\n')
                    .map_or(self.buffer.text.len(), |i| {
                        (byte + i + 1).min(self.buffer.text.len())
                    });
                if target_start < l_start {
                    self.buffer.anchor = l_end;
                    self.buffer.cursor = target_start;
                } else {
                    self.buffer.anchor = l_start;
                    self.buffer.cursor = target_end;
                }
                self.wrap_end = false;
            }
        }
        self.preferred_x = None;
        self.reset_caret(cx);
        cx.notify();
    }

    fn step_multiline_drag_scroll(&mut self, position: Point<Pixels>) -> bool {
        let Some(bounds) = self.viewport_bounds else {
            return false;
        };
        let content = self.content_height;
        let max_scroll = (content - bounds.size.height).max(px(0.));
        if max_scroll <= px(0.) {
            return false;
        }
        let delta = if position.y < bounds.top() {
            -px(16.)
        } else if position.y > bounds.bottom() {
            px(16.)
        } else {
            return false;
        };
        let next = (self.scroll_y + delta).clamp(px(0.), max_scroll);
        let applied = next - self.scroll_y;
        if applied == px(0.) {
            return false;
        }
        self.scroll_y = next;
        for (_, origin, _) in &mut self.rows {
            origin.y -= applied;
        }
        true
    }

    fn start_drag_scroll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drag_scroll.is_some() {
            return;
        }
        self.drag_scroll = Some(cx.spawn_in(window, async move |entity, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(30))
                    .await;
                let keep_running = entity
                    .update_in(cx, |this, window, cx| {
                        if !this.dragging || !this.focus.is_focused(window) {
                            this.stop_drag();
                            return false;
                        }
                        let Some(position) = this.drag_position else {
                            this.drag_scroll = None;
                            return false;
                        };
                        if !this.step_multiline_drag_scroll(position) {
                            this.drag_scroll = None;
                            return false;
                        }
                        if let Some((byte, wrap_end)) = this.hit_test_multiline(position) {
                            this.apply_drag_hit(byte, wrap_end, cx);
                        } else {
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) || !self.focus.is_focused(window) {
            self.stop_drag();
            return;
        }
        if !self.dragging {
            return;
        }
        self.drag_position = Some(event.position);
        let scrolled_outside = if self.multiline {
            if self.step_multiline_drag_scroll(event.position) {
                self.start_drag_scroll(window, cx);
                true
            } else {
                self.drag_scroll = None;
                false
            }
        } else {
            false
        };
        let hit = if self.multiline {
            self.hit_test_multiline(event.position)
        } else {
            self.character_index_for_point(event.position, window, cx)
                .map(|utf16| (self.buffer.utf8(utf16), false))
        };
        if let Some((byte, wrap_end)) = hit {
            self.apply_drag_hit(byte, wrap_end, cx);
            if !scrolled_outside {
                self.reveal = true;
            }
            cx.stop_propagation();
        } else if scrolled_outside {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn apply_a11y_selection(
        &mut self,
        selection: accesskit::TextSelection,
        cx: &mut Context<Self>,
    ) {
        let spans = self.a11y_runs.borrow();
        let Some((anchor, _)) = resolve_a11y_position_with_affinity(&spans, selection.anchor)
        else {
            return;
        };
        let Some((focus, focus_wrap_end)) =
            resolve_a11y_position_with_affinity(&spans, selection.focus)
        else {
            return;
        };
        let len = self.buffer.text.len();
        let anchor = clamp_char_boundary(&self.buffer.text, anchor.min(len));
        let cursor = clamp_char_boundary(&self.buffer.text, focus.min(len));
        self.buffer.move_to(anchor, false);
        self.buffer.move_to(cursor, true);
        self.wrap_end = focus_wrap_end && focus <= len;
        self.preferred_x = None;
        self.reveal = true;
        self.reset_caret(cx);
        cx.notify();
    }
}

fn clamp_char_boundary(text: &str, mut byte: usize) -> usize {
    byte = byte.min(text.len());
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.buffer.utf8(range.start)..self.buffer.utf8(range.end);
        *actual = Some(self.buffer.utf16(range.start)..self.buffer.utf16(range.end));
        Some(self.buffer.text[range].into())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = self.buffer.selection();
        Some(UTF16Selection {
            range: self.buffer.utf16(range.start)..self.buffer.utf16(range.end),
            reversed: self.buffer.cursor < self.buffer.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.buffer
            .marked
            .as_ref()
            .map(|range| self.buffer.utf16(range.start)..self.buffer.utf16(range.end))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.buffer.unmark();
        self.wrap_end = false;
        self.preferred_x = None;
        self.reset_caret(cx);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_text(range, text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        if range.is_none() && text.is_empty() && self.buffer.marked.is_none() {
            return;
        }
        if self.secret && !text.is_ascii() {
            self.changed(false, cx);
            return;
        }
        let end = text.encode_utf16().count();
        let accepted = self.buffer.replace_mode(
            range,
            text,
            Some(selected.unwrap_or(end..end)),
            self.multiline && !self.breadcrumb,
        );
        self.changed(accepted, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.multiline {
            let start_byte = self.buffer.utf8(range.start);
            let end_byte = self.buffer.utf8(range.end);
            let wrap_end = self.wrap_end && range.is_empty() && start_byte == self.buffer.cursor;
            let start = self.position_for_with_affinity(start_byte, wrap_end)?;
            let end = self.position_for_with_affinity(end_byte, end_byte > start_byte)?;
            let end_x = if end.y == start.y { end.x } else { start.x };
            return Some(Bounds::from_corners(
                point(start.x.min(end_x), start.y),
                point(start.x.max(end_x), start.y + self.line_height),
            ));
        }
        let (bounds, line) = self.layout.as_ref()?;
        let start = line.x_for_index(self.buffer.utf8(range.start));
        let end = line.x_for_index(self.buffer.utf8(range.end));
        Some(Bounds::from_corners(
            point(bounds.left() + start.min(end), bounds.top()),
            point(bounds.left() + start.max(end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        if self.multiline {
            return self
                .hit_test_multiline(position)
                .map(|(index, _)| self.buffer.utf16(index));
        }
        let (bounds, line) = self.layout.as_ref()?;
        Some(
            self.buffer.utf16(
                line.closest_index_for_x(position.x - bounds.left())
                    .min(self.buffer.text.len()),
            ),
        )
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.breadcrumb {
            register_title_bridge(window, cx.weak_entity(), cx);
        }
        if self.dragging && !self.focus.is_focused(window) {
            self.stop_drag();
        }
        let caret = self
            .caret
            .get_or_insert_with(|| Caret::new(&self.focus, window, cx));
        caret.update(cx, |caret, cx| {
            caret.set_enabled(self.buffer.selection().is_empty(), window, cx);
        });
        let colors = theme(window);
        let input = cx.entity();
        let weak_focus = cx.weak_entity();
        let weak_select = cx.weak_entity();
        let weak_replace = cx.weak_entity();
        let weak_set = cx.weak_entity();
        let a11y_layout = self.a11y_layout.clone();
        let a11y_runs = self.a11y_runs.clone();
        let read_only = self.read_only || crate::ui::a11y::is_window_input_blocked(window, cx);
        div()
            .id("text-input")
            .w_full()
            .min_w_0()
            .when(self.fill, |view| view.h_full())
            .when(!self.multiline, |view| view.min_h_0())
            .when(
                if self.multiline {
                    !self.breadcrumb
                } else {
                    !self.inline
                },
                |view| view.overflow_hidden(),
            )
            .when(!self.inline, |view| {
                view.when_else(self.multiline, |view| view.px_2(), |view| view.px_3())
                    .py_1()
                    .rounded(if self.multiline {
                        radius::MD
                    } else {
                        radius::FULL
                    })
                    .border_1()
                    .border_color(if self.focus.is_focused(window) {
                        colors.ring
                    } else {
                        colors.input
                    })
                    .bg(colors.card)
            })
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, action: &TypeDictation, window, cx| {
                if this.secret || this.read_only || !TypeDictation::takes(&this.focus, window, cx) {
                    return;
                }
                if let Some(text) = &action.text
                    && !this.replace_text(None, text, cx)
                {
                    return;
                }
                action.taken.store(true, Ordering::SeqCst);
            }))
            .role(if self.secret {
                Role::PasswordInput
            } else if self.multiline && !self.breadcrumb {
                Role::MultilineTextInput
            } else {
                Role::TextInput
            })
            .when_some(self.label.clone(), |view, label| {
                view.aria_label(match &self.title_date {
                    Some(dated) if dated.title == self.buffer.text => {
                        format!("{label}, {}", dated.date).into()
                    }
                    _ => label,
                })
            })
            .when(!self.placeholder.is_empty(), |view| {
                view.aria_placeholder(self.placeholder.clone())
            })
            .on_a11y_action(accesskit::Action::Focus, move |_, window, cx| {
                if crate::ui::a11y::is_window_input_blocked(window, cx) {
                    return;
                }
                let _ = weak_focus.update(cx, |this, cx| {
                    this.focus.focus(window, cx);
                    this.reset_caret(cx);
                    cx.notify();
                });
            })
            .on_a11y_action(
                accesskit::Action::SetTextSelection,
                move |data, window, cx| {
                    if crate::ui::a11y::is_window_input_blocked(window, cx) {
                        return;
                    }
                    if let Some(accesskit::ActionData::SetTextSelection(selection)) = data {
                        let selection = *selection;
                        let _ = weak_select.update(cx, |this, cx| {
                            this.apply_a11y_selection(selection, cx);
                        });
                    }
                },
            )
            .when(!read_only, |view| {
                view.on_a11y_action(
                    accesskit::Action::ReplaceSelectedText,
                    move |data, window, cx| {
                        if crate::ui::a11y::is_window_input_blocked(window, cx) {
                            return;
                        }
                        if let Some(accesskit::ActionData::Value(text)) = data {
                            let text = text.to_string();
                            let _ = weak_replace.update(cx, |this, cx| {
                                if !this.read_only {
                                    this.replace_text_in_range(None, &text, window, cx);
                                }
                            });
                        }
                    },
                )
                .on_a11y_action(
                    accesskit::Action::SetValue,
                    move |data, window, cx| {
                        if crate::ui::a11y::is_window_input_blocked(window, cx) {
                            return;
                        }
                        if let Some(accesskit::ActionData::Value(text)) = data {
                            let text = text.to_string();
                            let _ = weak_set.update(cx, |this, cx| {
                                if !this.read_only {
                                    let end = this.buffer.utf16(this.buffer.text.len());
                                    this.replace_text_in_range(Some(0..end), &text, window, cx);
                                }
                            });
                        }
                    },
                )
            })
            .when(window.is_a11y_active(), |view| {
                let text = if self.secret {
                    "*".repeat(self.buffer.text.len())
                } else {
                    self.buffer.text.clone()
                };
                let selection = (self.buffer.anchor, self.buffer.cursor);
                let focus_wrap_end = self.wrap_end;
                let multiline = self.multiline;
                view.aria_value(text.clone())
                    .a11y_synthetic_children(move |builder| {
                        if read_only {
                            builder.parent_node().set_read_only();
                        }
                        let geometry = a11y_layout.borrow();
                        let spans = emit_input_a11y_runs(
                            builder,
                            &text,
                            Some(selection),
                            focus_wrap_end,
                            multiline,
                            &geometry,
                        );
                        *a11y_runs.borrow_mut() = spans;
                    })
            })
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    cx.stop_propagation();
                    if this.buffer.marked.is_some() {
                        return;
                    }
                    let hit = if this.multiline {
                        this.hit_test_multiline(event.position)
                    } else {
                        this.character_index_for_point(event.position, window, cx)
                            .map(|utf16| (this.buffer.utf8(utf16), false))
                    };
                    if let Some((index, wrap_end)) = hit {
                        this.preferred_x = None;
                        if event.click_count == 2 {
                            let word = this.buffer.word_range(index);
                            this.buffer.anchor = word.start;
                            this.buffer.cursor = word.end;
                            this.wrap_end = false;
                            this.drag_mode = DragMode::Word(word.start, word.end);
                        } else if event.click_count >= 3 {
                            this.buffer.move_to(index, false);
                            let start = this.buffer.line_start();
                            let end = (this.buffer.line_end() + 1).min(this.buffer.text.len());
                            this.buffer.anchor = start;
                            this.buffer.cursor = end;
                            this.wrap_end = false;
                            this.drag_mode = DragMode::Line(start, end);
                        } else {
                            this.buffer.move_to(index, event.modifiers.shift);
                            this.wrap_end = wrap_end;
                            this.drag_mode = DragMode::Character;
                        }
                        this.dragging = true;
                    }
                    this.reset_caret(cx);
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.stop_drag()),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.stop_drag()),
            )
            .when(self.multiline, |view| {
                view.on_scroll(cx.listener(Self::scroll_wheel))
                    .child(MultilineText {
                        input: input.clone(),
                    })
            })
            .when(!self.multiline, |view| {
                let input_prepaint = input.clone();
                let wrapped = self.shows_wrapped_placeholder();
                view.when(wrapped, |view| {
                    view.relative().child(
                        div()
                            .py(px(2.))
                            .text_size(self.text_size)
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(wrapped_text(self.placeholder.clone())),
                    )
                })
                .child(
                    canvas(
                        move |bounds, window, cx| {
                            input_prepaint.update(cx, |this, cx| {
                                this.prepaint_single_line(bounds, window, cx)
                            })
                        },
                        move |bounds, origin, window, cx| {
                            let input_for_drag = input.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase == DispatchPhase::Bubble {
                                        input_for_drag.update(cx, |this, cx| {
                                            this.mouse_move(event, window, cx)
                                        });
                                    }
                                },
                            );
                            let mask = input.read(cx).single_line_mask(bounds);
                            window.with_content_mask(mask, |window| {
                                input.update(cx, |this, cx| {
                                    this.paint_single_line(bounds, origin, window, cx)
                                })
                            });
                        },
                    )
                    .when(wrapped, |line| line.absolute().top_0().left_0())
                    .w_full()
                    .min_w_0()
                    .h(px(24.)),
                )
            })
    }
}

impl TextInput {
    fn visible_height(&self, content: Pixels, line_height: Pixels) -> Pixels {
        visible_height(content, line_height, self.min_rows, self.max_rows)
    }

    pub fn dated_text(&self) -> String {
        let suffix = self
            .title_date
            .as_ref()
            .and_then(|dated| dated.suffix(&self.buffer.text));
        format!("{}{}", self.buffer.text, suffix.unwrap_or_default())
    }

    fn display_text(&self) -> String {
        if self.buffer.text.is_empty() {
            self.placeholder.clone()
        } else {
            self.dated_text()
        }
    }

    fn prepaint_single_line(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Point<Pixels> {
        let colors = theme(window);
        let showing_placeholder = self.buffer.text.is_empty();
        let text: SharedString = if showing_placeholder {
            self.placeholder.clone()
        } else if self.secret {
            "*".repeat(self.buffer.text.len())
        } else {
            self.buffer.text.clone()
        }
        .into();
        let focused = self.focus.is_focused(window);
        let text_color = if self.breadcrumb && !is_dark(window) {
            rgb(0x404040).into()
        } else if self.muted && !focused {
            colors.muted_foreground
        } else {
            colors.foreground
        };
        let underline =
            (self.breadcrumb && !showing_placeholder && focused).then_some(UnderlineStyle {
                color: Some(text_color),
                thickness: px(1.),
                wavy: false,
            });
        let font = self.line_font(window);
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color: if showing_placeholder {
                colors.muted_foreground
            } else {
                text_color
            },
            background_color: None,
            underline,
            strikethrough: None,
        };
        let runs = build_marked_runs(
            text.len(),
            if showing_placeholder {
                None
            } else {
                self.buffer.marked.clone()
            },
            run,
            colors.foreground,
        );
        let line = window
            .text_system()
            .shape_line(text.clone(), self.text_size, &runs, None);
        let cursor_x = if showing_placeholder {
            px(0.)
        } else {
            line.x_for_index(self.buffer.cursor)
        };
        let available = (bounds.size.width - px(2.)).max(px(1.));
        self.scroll = if focused {
            horizontal_scroll(self.scroll, cursor_x, line.width, available)
        } else {
            px(0.)
        };
        self.ellipsized = (self.breadcrumb
            && !showing_placeholder
            && !focused
            && line.width > bounds.size.width)
            .then(|| {
                let (text, runs) = window
                    .text_system()
                    .line_wrapper(font, self.text_size)
                    .truncate_line(text, bounds.size.width, "…", &runs, gpui::TruncateFrom::End);
                window
                    .text_system()
                    .shape_line(text, self.text_size, &runs, None)
            });
        let origin = point(bounds.left() - self.scroll, bounds.top());
        let line_bounds = Bounds::new(origin, bounds.size);
        {
            let mut a11y = self.a11y_layout.borrow_mut();
            a11y.scale = window.scale_factor();
            a11y.line_height = bounds.size.height;
            a11y.showing_placeholder = showing_placeholder;
            a11y.fallback_origin = Some(origin);
            a11y.multiline.clear();
            a11y.single_line = Some((line_bounds, line.clone()));
        }
        self.layout = Some((line_bounds, line));
        origin
    }

    fn single_line_mask(&self, bounds: Bounds<Pixels>) -> Option<ContentMask<Pixels>> {
        let (_, line) = self.layout.as_ref().filter(|_| self.inline)?;
        let room = bounds.size.height / 2.;
        let past = |at_edge: bool| if at_edge { room } else { px(0.) };
        Some(ContentMask {
            bounds: bounds.extend(gpui::Edges {
                top: room,
                right: past(line.width - self.scroll <= bounds.size.width),
                bottom: room,
                left: past(self.scroll <= px(0.)),
            }),
        })
    }

    fn paint_single_line(
        &mut self,
        bounds: Bounds<Pixels>,
        origin: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let colors = theme(window);
        let Some((_, line)) = self.layout.clone() else {
            return;
        };
        let painted = self.ellipsized.clone().unwrap_or_else(|| line.clone());
        let selected = self.buffer.selection();
        if self.focus.is_focused(window)
            && (!selected.is_empty()
                || self
                    .caret
                    .as_ref()
                    .is_some_and(|caret| caret.read(cx).visible(window)))
        {
            let (spans, color) = if selected.is_empty() {
                let x = if self.buffer.text.is_empty() {
                    px(0.)
                } else {
                    line.x_for_index(selected.start)
                };
                (vec![x..x], colors.foreground)
            } else {
                (
                    line.x_ranges_for_range(selected).to_vec(),
                    text_selection(window),
                )
            };
            for span in spans {
                window.paint_quad(fill(
                    Bounds::new(
                        point(origin.x + span.start, bounds.top()),
                        size((span.end - span.start).max(px(1.)), bounds.size.height),
                    ),
                    color,
                ));
            }
        }
        if !self.shows_wrapped_placeholder()
            && let Err(error) = painted.paint(
                origin,
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            )
        {
            tracing::error!(%error, "input text paint failed");
        }
        self.handle_input(bounds, window, cx);
    }

    fn handle_input(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.handle_input(
            &self.focus,
            crate::zoom::ZoomedInput(ElementInputHandler::new(bounds, cx.entity())),
            cx,
        );
        let head = self.buffer.utf16(self.buffer.cursor);
        if let Some(position) = self.bounds_for_range(head..head, bounds, window, cx)
            && let Some(caret) = &self.caret
        {
            caret.update(cx, |caret, _| caret.report(position, bounds, window));
        }
    }

    fn position_for_with_affinity(&self, index: usize, wrap_end: bool) -> Option<Point<Pixels>> {
        let (range, origin, line) = self
            .rows
            .iter()
            .find(|(range, _, _)| index <= range.end)
            .or(self.rows.last())?;
        let local = index.saturating_sub(range.start).min(line.len());
        Some(*origin + position_in_wrapped_line(line, local, self.line_height, wrap_end))
    }

    fn hit_test_multiline(&self, position: Point<Pixels>) -> Option<(usize, bool)> {
        if self.buffer.text.is_empty() {
            return Some((0, false));
        }
        let (range, origin, line) = self
            .rows
            .iter()
            .rev()
            .find(|(_, origin, _)| position.y >= origin.y)
            .or(self.rows.first())?;
        let local = position - *origin;
        let (local_byte, wrap_end) = hit_test_wrapped_line(line, local, self.line_height);
        Some((
            (range.start + local_byte.min(range.len())).min(self.buffer.text.len()),
            wrap_end,
        ))
    }

    fn visual_line_boundary(&self, end: bool) -> (usize, bool) {
        if self.rows.is_empty() || self.buffer.text.is_empty() {
            return (
                if end {
                    self.buffer.line_end()
                } else {
                    self.buffer.line_start()
                },
                false,
            );
        }
        let Some((range, _, line)) = self
            .rows
            .iter()
            .find(|(range, _, _)| self.buffer.cursor <= range.end)
            .or(self.rows.last())
        else {
            return (
                if end {
                    self.buffer.line_end()
                } else {
                    self.buffer.line_start()
                },
                false,
            );
        };
        let local = self
            .buffer
            .cursor
            .saturating_sub(range.start)
            .min(line.len());
        let vrows = editable_visual_rows(line, range.len());
        let row_ix = visual_row_for_index(&vrows, local, self.wrap_end);
        let vrow = &vrows[row_ix];
        if end {
            let is_soft_wrap = row_ix + 1 < vrows.len();
            (
                (range.start + vrow.bytes.end).min(self.buffer.text.len()),
                is_soft_wrap,
            )
        } else {
            (
                (range.start + vrow.bytes.start).min(self.buffer.text.len()),
                false,
            )
        }
    }

    fn vertical_target(&mut self, up: bool) -> Option<(usize, bool)> {
        if self.rows.is_empty() || self.buffer.text.is_empty() {
            return None;
        }
        let mut flat: Vec<(usize, usize, VisualRow)> = Vec::new();
        for (source_ix, (range, _, line)) in self.rows.iter().enumerate() {
            let vrows = editable_visual_rows(line, range.len());
            let count = vrows.len();
            for vrow in vrows {
                flat.push((source_ix, count, vrow));
            }
        }
        let source_ix = self
            .rows
            .iter()
            .position(|(range, _, _)| self.buffer.cursor <= range.end)
            .unwrap_or(self.rows.len() - 1);
        let (cur_range, _, cur_line) = &self.rows[source_ix];
        let local = self
            .buffer
            .cursor
            .saturating_sub(cur_range.start)
            .min(cur_line.len());
        let cur_vrows = editable_visual_rows(cur_line, cur_range.len());
        let cur_vrow_ix = visual_row_for_index(&cur_vrows, local, self.wrap_end);
        let cur_flat_ix = flat
            .iter()
            .position(|(s, _, v)| *s == source_ix && v.row_ix == cur_vrow_ix)?;
        let cur_x = visual_row_x(cur_line, &cur_vrows[cur_vrow_ix], local);
        let target_x = *self.preferred_x.get_or_insert(cur_x);
        if up {
            if cur_flat_ix == 0 {
                return None;
            }
            let (target_source_ix, row_count, ref target_vrow) = flat[cur_flat_ix - 1];
            let (range, _, line) = &self.rows[target_source_ix];
            let (local_byte, wrap_end) =
                hit_test_visual_row(line, target_vrow, row_count, target_x);
            Some((
                (range.start + local_byte.min(range.len())).min(self.buffer.text.len()),
                wrap_end,
            ))
        } else {
            if cur_flat_ix + 1 >= flat.len() {
                return None;
            }
            let (target_source_ix, row_count, ref target_vrow) = flat[cur_flat_ix + 1];
            let (range, _, line) = &self.rows[target_source_ix];
            let (local_byte, wrap_end) =
                hit_test_visual_row(line, target_vrow, row_count, target_x);
            Some((
                (range.start + local_byte.min(range.len())).min(self.buffer.text.len()),
                wrap_end,
            ))
        }
    }

    fn logical_vertical_target(&self, up: bool) -> usize {
        let starts = std::iter::once(0)
            .chain(self.buffer.text.match_indices('\n').map(|(i, _)| i + 1))
            .collect::<Vec<_>>();
        let row = starts
            .partition_point(|start| *start <= self.buffer.cursor)
            .saturating_sub(1);
        let column = self.buffer.text[starts[row]..self.buffer.cursor]
            .chars()
            .count();
        let target = if up {
            row.saturating_sub(1)
        } else {
            (row + 1).min(starts.len() - 1)
        };
        if target == row {
            return if up { 0 } else { self.buffer.text.len() };
        }
        let line = self.buffer.text[starts[target]..]
            .split('\n')
            .next()
            .unwrap_or("");
        starts[target]
            + line
                .char_indices()
                .nth(column)
                .map_or(line.len(), |(i, _)| i)
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let content = self.content_height;
        let viewport = self.viewport_height;
        if content <= viewport {
            return;
        }
        let delta = event.delta.pixel_delta(self.line_height).y;
        let scroll = (self.scroll_y - delta).clamp(px(0.), content - viewport);
        if scroll != self.scroll_y {
            self.scroll_y = scroll;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn prepaint_multiline(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        let colors = theme(window);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = style.line_height_in_pixels(window.rem_size());
        let showing_placeholder = self.buffer.text.is_empty();
        let text = self.display_text();
        let base = TextRun {
            len: text.len(),
            font: style.font(),
            color: if showing_placeholder || (self.muted && !self.focus.is_focused(window)) {
                colors.muted_foreground
            } else {
                colors.foreground
            },
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = build_marked_runs(
            text.len(),
            if showing_placeholder {
                None
            } else {
                self.buffer.marked.clone()
            },
            base,
            colors.foreground,
        );
        let wrap_width = (bounds.size.width > px(0.)).then_some(bounds.size.width);
        let lines = window
            .text_system()
            .shape_text(text.into(), font_size, &runs, wrap_width, None)
            .unwrap_or_default();
        self.line_height = line_height;
        self.viewport_height = bounds.size.height;
        self.viewport_bounds = Some(bounds);
        let mut start = 0;
        let mut top = px(0.);
        let mut rows = Vec::with_capacity(lines.len());
        let typed = if showing_placeholder {
            usize::MAX
        } else {
            self.buffer.text.len()
        };
        for line in lines {
            let range = start..(start + line.len()).min(typed);
            start = range.end + 1;
            let height = line.size(line_height).height.max(line_height);
            rows.push((range, point(px(0.), top), line));
            top += height + self.paragraph_gap;
        }
        let content = if rows.is_empty() {
            line_height
        } else {
            (top - self.paragraph_gap).max(line_height)
        };
        let scale = window.scale_factor();
        let content = px((content.as_f32() * scale).ceil() / scale);
        self.content_height = content;
        self.rows = rows;
        if std::mem::take(&mut self.reveal)
            && self.focus.is_focused(window)
            && let Some(caret) = self.position_for_with_affinity(self.buffer.cursor, self.wrap_end)
        {
            self.scroll_y = reveal_scroll(self.scroll_y, caret.y, line_height, bounds.size.height);
        }
        self.scroll_y = self
            .scroll_y
            .clamp(px(0.), (content - bounds.size.height).max(px(0.)));
        let offset = point(bounds.left(), bounds.top() - self.scroll_y);
        for (_, origin, _) in &mut self.rows {
            *origin += offset;
        }
        let mut a11y = self.a11y_layout.borrow_mut();
        a11y.scale = window.scale_factor();
        a11y.line_height = line_height;
        a11y.showing_placeholder = showing_placeholder;
        a11y.fallback_origin = Some(offset);
        a11y.single_line = None;
        a11y.multiline.clear();
        for (range, origin, line) in &self.rows {
            a11y.multiline
                .push((range.clone(), *origin, Arc::clone(line)));
        }
    }

    fn paint_multiline(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let colors = theme(window);
        let line_height = self.line_height;
        let focused = self.focus.is_focused(window);
        let caret_visible = self
            .caret
            .as_ref()
            .is_some_and(|caret| caret.read(cx).visible(window));
        let selected = self.buffer.selection();
        let mut mask = ContentMask { bounds };
        if self.breadcrumb {
            let below = self.content_height - self.scroll_y - bounds.size.height;
            let room = |at_edge: bool| if at_edge { line_height } else { px(0.) };
            mask.bounds = bounds.extend(gpui::Edges {
                top: room(self.scroll_y < px(1.)),
                right: line_height,
                bottom: room(below < px(1.)),
                left: line_height,
            });
        }
        window.with_content_mask(Some(mask), |window| {
            if focused && !self.buffer.text.is_empty() && !selected.is_empty() {
                let color = text_selection(window);
                for (range, origin, line) in &self.rows {
                    if selected.start > range.end || selected.end < range.start {
                        continue;
                    }
                    let local_start = selected.start.saturating_sub(range.start).min(line.len());
                    let local_end = selected.end.saturating_sub(range.start).min(line.len());
                    let trailing_nl = selected.end > range.end;
                    for rect in range_rects_in_wrapped_line(
                        line,
                        *origin,
                        line_height,
                        local_start..local_end,
                        trailing_nl,
                    ) {
                        window.paint_quad(fill(rect, color));
                    }
                }
            } else if focused && caret_visible && selected.is_empty() {
                let caret = if self.buffer.text.is_empty() {
                    self.rows
                        .first()
                        .map(|(_, origin, _)| *origin)
                        .or(Some(bounds.origin))
                } else {
                    self.position_for_with_affinity(self.buffer.cursor, self.wrap_end)
                };
                if let Some(caret) = caret {
                    window.paint_quad(fill(
                        Bounds::new(caret, size(px(1.), line_height)),
                        colors.foreground,
                    ));
                }
            }
            for (_, origin, line) in &self.rows {
                if origin.y > bounds.bottom() {
                    break;
                }
                if origin.y + line.size(line_height).height < bounds.top() {
                    continue;
                }
                if let Err(error) =
                    line.paint(*origin, line_height, TextAlign::Left, None, window, cx)
                {
                    tracing::error!(%error, "input text paint failed");
                }
            }
        });
        self.handle_input(bounds, window, cx);
    }
}

fn build_marked_runs(
    text_len: usize,
    marked: Option<Range<usize>>,
    base: TextRun,
    underline_color: gpui::Hsla,
) -> Vec<TextRun> {
    let Some(marked) = marked else {
        return vec![base];
    };
    let start = marked.start.min(text_len);
    let end = marked.end.min(text_len).max(start);
    if start == end {
        return vec![base];
    }
    let runs: Vec<TextRun> = [
        TextRun {
            len: start,
            ..base.clone()
        },
        TextRun {
            len: end - start,
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(underline_color),
                wavy: false,
            }),
            ..base.clone()
        },
        TextRun {
            len: text_len - end,
            ..base.clone()
        },
    ]
    .into_iter()
    .filter(|run| run.len > 0)
    .collect();
    if runs.is_empty() { vec![base] } else { runs }
}

struct TextRunGeometry<'a> {
    row_top: Pixels,
    row_origin_x: Pixels,
    line_height: Pixels,
    scale: f32,
    soft_wrap_end: bool,
    measure_x: Option<&'a dyn Fn(usize) -> Pixels>,
}

type PendingA11yRun = (accesskit::NodeId, accesskit::Node, usize, Vec<usize>, bool);

fn push_text_run_chunks<B: super::a11y::A11yTreeSink>(
    builder: &mut B,
    runs: &mut Vec<PendingA11yRun>,
    slice: &str,
    global_byte_start: usize,
    geometry: TextRunGeometry<'_>,
) {
    let TextRunGeometry {
        row_top,
        row_origin_x,
        line_height,
        scale,
        soft_wrap_end,
        measure_x,
    } = geometry;
    let graphemes: Vec<(usize, &str)> = slice.grapheme_indices(true).collect();
    let chunks: Vec<&[(usize, &str)]> = if graphemes.is_empty() {
        vec![&graphemes[..]]
    } else {
        graphemes.chunks(u8::MAX as usize).collect()
    };
    let first = runs.len();
    let chunk_count = chunks.len();
    for (chunk_ix, chunk) in chunks.into_iter().enumerate() {
        let start = chunk.first().map_or(0, |(offset, _)| *offset);
        let end = chunk.last().map_or(0, |(offset, g)| offset + g.len());
        let mut run = accesskit::Node::new(Role::TextRun);
        run.set_value(&slice[start..end]);
        run.set_text_direction(accesskit::TextDirection::LeftToRight);
        run.set_character_lengths(
            chunk
                .iter()
                .map(|(_, g)| g.len().min(u8::MAX as usize) as u8)
                .collect::<Vec<_>>(),
        );
        let mut previous_space = true;
        let mut word_starts = Vec::new();
        for (index, (_, grapheme)) in chunk.iter().enumerate() {
            let space = grapheme.chars().all(char::is_whitespace);
            if previous_space && !space {
                word_starts.push(index as u8);
            }
            previous_space = space;
        }
        run.set_word_starts(word_starts);
        if scale > 0.0 && line_height > px(0.) {
            if let Some(x_at) = measure_x {
                let run_start_x = x_at(start);
                let mut positions = Vec::with_capacity(chunk.len());
                let mut widths = Vec::with_capacity(chunk.len());
                let mut max_end_x = run_start_x;
                for (offset, grapheme) in chunk {
                    if *grapheme == "\n" || *grapheme == "\r\n" {
                        let rel = (f32::from(max_end_x - run_start_x) * scale).max(0.0);
                        positions.push(rel);
                        widths.push(0.0);
                    } else {
                        let gx0 = x_at(*offset);
                        let gx1 = x_at(*offset + grapheme.len());
                        max_end_x = max_end_x.max(gx1);
                        positions.push((f32::from(gx0 - run_start_x) * scale).max(0.0));
                        widths.push((f32::from(gx1 - gx0) * scale).max(0.0));
                    }
                }
                let run_width = (max_end_x - run_start_x).max(px(0.));
                run.set_bounds(to_accesskit_rect(
                    Bounds::new(
                        point(row_origin_x + run_start_x, row_top),
                        size(run_width, line_height),
                    ),
                    scale,
                ));
                run.set_character_positions(positions);
                run.set_character_widths(widths);
            } else {
                run.set_bounds(to_accesskit_rect(
                    Bounds::new(point(row_origin_x, row_top), size(px(0.), line_height)),
                    scale,
                ));
                run.set_character_positions(vec![0.0; chunk.len()]);
                run.set_character_widths(vec![0.0; chunk.len()]);
            }
        }
        let id = builder.synthetic_node_id(("text-run", runs.len()));
        if runs.len() > first {
            let previous = runs.last_mut().expect("run");
            previous.1.set_next_on_line(id);
            run.set_previous_on_line(previous.0);
        }
        let lengths = chunk.iter().map(|(_, g)| g.len()).collect();
        let is_soft_wrap_end = soft_wrap_end && chunk_ix + 1 == chunk_count;
        runs.push((
            id,
            run,
            global_byte_start + start,
            lengths,
            is_soft_wrap_end,
        ));
    }
}

fn emit_input_a11y_runs<B: super::a11y::A11yTreeSink>(
    builder: &mut B,
    text: &str,
    selection: Option<(usize, usize)>,
    focus_wrap_end: bool,
    multiline: bool,
    geometry: &A11yInputLayout,
) -> Vec<A11yRunSpan> {
    let mut runs: Vec<PendingA11yRun> = Vec::new();
    let scale = geometry.scale;
    let line_height = geometry.line_height;

    if !multiline
        && !geometry.showing_placeholder
        && let Some((bounds, line)) = &geometry.single_line
        && line.len() == text.len()
    {
        let x_lookup = LineXLookup::new(line);
        let measure = |offset: usize| x_lookup.x_for_index(offset);
        push_text_run_chunks(
            builder,
            &mut runs,
            text,
            0,
            TextRunGeometry {
                row_top: bounds.top(),
                row_origin_x: bounds.left(),
                line_height: bounds.size.height,
                scale,
                soft_wrap_end: false,
                measure_x: Some(&measure),
            },
        );
    } else if multiline
        && !geometry.showing_placeholder
        && !geometry.multiline.is_empty()
        && geometry
            .multiline
            .last()
            .is_some_and(|(range, _, _)| range.end <= text.len())
    {
        let mut covered = 0usize;
        for (source_ix, (range, origin, line)) in geometry.multiline.iter().enumerate() {
            if range.start != covered || range.end > text.len() {
                break;
            }
            let has_newline =
                range.end < text.len() && text.as_bytes().get(range.end) == Some(&b'\n');
            let x_lookup = LineXLookup::new(&line.unwrapped_layout);
            let vrows = wrapped_visual_rows(line);
            let last_vrow_ix = vrows.len().saturating_sub(1);
            for vrow in &vrows {
                if vrow.row_ix > 0 && vrow.bytes.start >= range.len() {
                    break;
                }
                let row_global_start = range.start + vrow.bytes.start;
                let mut row_global_end = (range.start + vrow.bytes.end).min(range.end);
                let soft_wrap_end = vrow.row_ix < last_vrow_ix && row_global_end < range.end;
                if has_newline && vrow.row_ix == last_vrow_ix {
                    row_global_end += 1;
                }
                if !text.is_char_boundary(row_global_start)
                    || !text.is_char_boundary(row_global_end)
                {
                    continue;
                }
                let slice = &text[row_global_start..row_global_end];
                let measure = |offset_in_slice: usize| {
                    let local_in_line = (vrow.bytes.start + offset_in_slice).min(vrow.bytes.end);
                    x_lookup.visual_row_x(vrow, local_in_line)
                };
                push_text_run_chunks(
                    builder,
                    &mut runs,
                    slice,
                    row_global_start,
                    TextRunGeometry {
                        row_top: origin.y + line_height * vrow.row_ix as f32,
                        row_origin_x: origin.x,
                        line_height,
                        scale,
                        soft_wrap_end,
                        measure_x: Some(&measure),
                    },
                );
            }
            covered = range.end + usize::from(has_newline);
            if source_ix + 1 == geometry.multiline.len()
                && has_newline
                && text.ends_with('\n')
                && covered == text.len()
            {
                let trailing_y = origin.y + line.size(line_height).height;
                push_text_run_chunks(
                    builder,
                    &mut runs,
                    "",
                    text.len(),
                    TextRunGeometry {
                        row_top: trailing_y,
                        row_origin_x: origin.x,
                        line_height,
                        scale,
                        soft_wrap_end: false,
                        measure_x: None,
                    },
                );
            }
        }
    }

    if runs.is_empty() {
        let origin = geometry.fallback_origin.unwrap_or_default();
        let mut line_start = 0;
        let trailing = (text.is_empty() || text.ends_with('\n')).then_some("");
        for (line_ix, line) in text.split_inclusive('\n').chain(trailing).enumerate() {
            push_text_run_chunks(
                builder,
                &mut runs,
                line,
                line_start,
                TextRunGeometry {
                    row_top: origin.y + line_height * line_ix as f32,
                    row_origin_x: origin.x,
                    line_height,
                    scale,
                    soft_wrap_end: false,
                    measure_x: None,
                },
            );
            line_start += line.len();
        }
    }

    let position = |offset: usize, prefer_wrap_end: bool| {
        if prefer_wrap_end
            && let Some((id, _, _, lengths, _)) =
                runs.iter().find(|(_, _, start, lengths, wrap)| {
                    *wrap && *start + lengths.iter().sum::<usize>() == offset
                })
        {
            return Some(accesskit::TextPosition {
                node: *id,
                character_index: lengths.len(),
            });
        }
        let (id, _, start, lengths, _) = runs
            .iter()
            .rev()
            .find(|(_, _, start, _, _)| *start <= offset)
            .or(runs.first())?;
        let mut byte = *start;
        let character_index = lengths
            .iter()
            .take_while(|length| {
                let before = byte < offset;
                byte += **length;
                before
            })
            .count();
        Some(accesskit::TextPosition {
            node: *id,
            character_index,
        })
    };
    let selection = selection.and_then(|(anchor, focus)| {
        Some(accesskit::TextSelection {
            anchor: position(anchor, false)?,
            focus: position(focus, focus_wrap_end)?,
        })
    });
    if let Some(selection) = selection {
        builder.parent_node().set_text_selection(selection);
    }
    let mut spans = Vec::with_capacity(runs.len());
    for (id, run, byte_start, char_lengths, soft_wrap_end) in runs {
        builder.push_child(id, run);
        spans.push(A11yRunSpan {
            id,
            byte_start,
            char_lengths,
            soft_wrap_end,
        });
    }
    spans
}

fn visible_height(content: Pixels, line_height: Pixels, min: usize, max: Option<usize>) -> Pixels {
    let height = content.max(line_height * min as f32);
    max.map_or(height, |max| height.min(line_height * max as f32))
}

fn reveal_scroll(
    scroll: Pixels,
    caret_top: Pixels,
    line_height: Pixels,
    viewport: Pixels,
) -> Pixels {
    scroll
        .min(caret_top)
        .max(caret_top + line_height - viewport)
        .max(px(0.))
}

struct MultilineText {
    input: Entity<TextInput>,
}

impl Element for MultilineText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let input = self.input.clone();
        let (fill, gap) = (input.read(cx).fill, input.read(cx).paragraph_gap);
        let style = window.text_style();
        let font = style.font();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = style.line_height_in_pixels(window.rem_size());
        let mut layout = Style::default();
        layout.size.width = relative(1.).into();
        layout.min_size.width = px(0.).into();
        if fill {
            layout.size.height = relative(1.).into();
        }
        let layout_id =
            window.request_measured_layout(layout, move |known, available, window, cx| {
                let wrap_width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) if width > px(0.) => Some(width),
                    _ => None,
                });
                let input = input.read(cx);
                let text = input.display_text();
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: gpui::black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_text(text.into(), font_size, &[run], wrap_width, None)
                    .ok();
                let measured_width = wrap_width.unwrap_or_else(|| {
                    shaped
                        .as_ref()
                        .map(|lines| lines.iter().map(|l| l.width()).fold(px(0.), Pixels::max))
                        .unwrap_or(px(0.))
                });
                let height = known.height.unwrap_or_else(|| {
                    let content = shaped
                        .as_ref()
                        .filter(|lines| !lines.is_empty())
                        .map(|lines| {
                            let total = lines.iter().fold(px(0.), |acc, line| {
                                acc + line.size(line_height).height.max(line_height)
                            });
                            total + gap * lines.len().saturating_sub(1) as f32
                        })
                        .unwrap_or(line_height);
                    input.visible_height(content, line_height)
                });
                size(measured_width, height)
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.input
            .update(cx, |this, cx| this.prepaint_multiline(bounds, window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.input.clone();
        window.on_mouse_event({
            let input = input.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    input.update(cx, |this, cx| this.mouse_move(event, window, cx));
                }
            }
        });
        input.update(cx, |this, cx| this.paint_multiline(bounds, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{LineLayout, ShapedGlyph, ShapedRun, WrapBoundary};
    use std::sync::Arc;

    fn synthetic_wrapped_layout(
        text: &str,
        glyph_width: f32,
        wrap_at_bytes: &[usize],
    ) -> WrappedLineLayout {
        let mut glyphs = Vec::new();
        let mut x = 0.0f32;
        for (byte_ix, _) in text.char_indices() {
            glyphs.push(ShapedGlyph {
                id: gpui::GlyphId(byte_ix as u32),
                position: point(px(x), px(0.)),
                index: byte_ix,
                is_emoji: false,
            });
            x += glyph_width;
        }
        let wrap_boundaries = wrap_at_bytes
            .iter()
            .map(|&byte| {
                let glyph_ix = glyphs
                    .iter()
                    .position(|g| g.index == byte)
                    .expect("wrap boundary at glyph start");
                WrapBoundary {
                    run_ix: 0,
                    glyph_ix,
                }
            })
            .collect();
        WrappedLineLayout {
            unwrapped_layout: Arc::new(LineLayout {
                font_size: px(14.),
                width: px(x),
                ascent: px(12.),
                descent: px(-4.),
                runs: vec![ShapedRun {
                    font_id: gpui::FontId(0),
                    glyphs,
                }],
                len: text.len(),
            }),
            wrap_boundaries,
            wrap_width: Some(px(glyph_width * 6.)),
        }
    }

    #[test]
    fn horizontal_scroll_resets_after_text_shrinks_or_input_widens() {
        assert_eq!(
            horizontal_scroll(px(800.), px(57.), px(57.), px(226.)),
            px(0.)
        );
        assert_eq!(
            horizontal_scroll(px(800.), px(1024.), px(1024.), px(1200.)),
            px(0.)
        );
        assert_eq!(
            horizontal_scroll(px(800.), px(0.), px(0.), px(226.)),
            px(0.)
        );
    }

    #[test]
    fn multiline_rows_grow_from_the_minimum_to_the_cap() {
        let line = px(20.);
        assert_eq!(visible_height(px(20.), line, 3, Some(3)), px(60.));
        assert_eq!(visible_height(px(180.), line, 3, Some(3)), px(60.));
        assert_eq!(visible_height(px(180.), line, 1, None), px(180.));
        assert_eq!(visible_height(px(80.), line, 2, Some(5)), px(80.));
    }

    #[test]
    fn caret_reveal_scrolls_the_least_to_show_its_row() {
        let line = px(20.);
        assert_eq!(reveal_scroll(px(0.), px(100.), line, px(60.)), px(60.));
        assert_eq!(reveal_scroll(px(80.), px(20.), line, px(60.)), px(20.));
        assert_eq!(reveal_scroll(px(20.), px(40.), line, px(60.)), px(20.));
    }

    #[test]
    fn horizontal_scroll_keeps_caret_visible_within_text_extent() {
        assert_eq!(
            horizontal_scroll(px(0.), px(1024.), px(1024.), px(226.)),
            px(798.)
        );
        assert_eq!(
            horizontal_scroll(px(798.), px(0.), px(1024.), px(226.)),
            px(0.)
        );
        assert_eq!(
            horizontal_scroll(px(100.), px(200.), px(1024.), px(226.)),
            px(100.)
        );
    }

    #[test]
    fn wrapped_visual_row_hit_testing_selection_rects_and_affinity() {
        let layout = synthetic_wrapped_layout("hello world", 10.0, &[6]);
        let line_height = px(20.);
        let origin = point(px(10.), px(50.));

        assert_eq!(
            position_in_wrapped_line(&layout, 6, line_height, false),
            point(px(0.), px(20.))
        );
        assert_eq!(
            position_in_wrapped_line(&layout, 6, line_height, true),
            point(px(60.), px(0.))
        );

        let rects = range_rects_in_wrapped_line(&layout, origin, line_height, 6..11, false);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].origin, point(px(10.), px(70.)));
        assert_eq!(rects[0].size, size(px(50.), px(20.)));

        assert_eq!(
            hit_test_wrapped_line(&layout, point(px(26.), px(40.)), line_height),
            (9, false)
        );
        assert_eq!(
            hit_test_wrapped_line(&layout, point(px(200.), px(5.)), line_height),
            (6, true)
        );
        assert_eq!(
            hit_test_wrapped_line(&layout, point(px(200.), px(25.)), line_height),
            (11, false)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn right_to_left_text_wraps_and_selects_in_reading_order() {
        let text_system = gpui::WindowTextSystem::new(Arc::new(gpui::TextSystem::new(
            gpui_platform::current_platform(true).text_system(),
        )));
        let width = px(140.);
        let line_height = px(20.);
        for text in [
            "15 يناير هو موعد إطلاق Anarlog 2.0 مع فريق Acme Corp في القاهرة",
            "3 ימים נותרו עד להשקה של Anarlog 2.0 עם הצוות של Acme Corp היום",
        ] {
            let run = TextRun {
                len: text.len(),
                font: gpui::font(".SystemUIFont"),
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let lines = text_system
                .shape_text(text.into(), px(14.), &[run], Some(width), None)
                .unwrap();
            let line = &lines[0];
            let rows = wrapped_visual_rows(line);
            assert!(rows.len() > 2, "{text:?} should wrap");
            assert_eq!(rows[0].bytes.start, 0);
            assert_eq!(rows[rows.len() - 1].bytes.end, text.len());
            for (row, next) in rows.iter().zip(&rows[1..]) {
                assert_eq!(row.bytes.end, next.bytes.start);
            }

            let select = |range| {
                range_rects_in_wrapped_line(line, Point::default(), line_height, range, false)
            };
            for (row, rect) in rows.iter().zip(select(0..text.len())) {
                assert_eq!(rect.top(), line_height * row.row_ix as f32);
                assert!(rect.left() >= px(0.) && rect.right() <= width);
            }
            let digits = text.find(' ').unwrap();
            let number = select(0..digits);
            assert_eq!(number.len(), 1);
            assert_eq!(number[0].top(), px(0.));
            let first_word = select(digits + 1..digits + 3);
            assert!(number[0].left() > first_word[0].left());

            let start = position_in_wrapped_line(line, digits + 1, line_height, false);
            let end = position_in_wrapped_line(line, text.len(), line_height, false);
            assert_eq!(start.y, px(0.));
            assert_eq!(end.y, line_height * (rows.len() - 1) as f32);
            let caret = |x: Pixels, y: Pixels| {
                hit_test_wrapped_line(line, point(x, y + px(10.)), line_height).0
            };
            assert_eq!(caret(start.x - px(1.), start.y), digits + 1);
            assert_eq!(caret(px(-20.), end.y), text.len());
        }
    }

    #[test]
    fn build_marked_runs_filters_empty_slices_and_clamps_bounds() {
        let base = TextRun {
            len: 5,
            font: gpui::Font {
                family: "sans".into(),
                features: gpui::FontFeatures::default(),
                fallbacks: None,
                weight: gpui::FontWeight::NORMAL,
                style: gpui::FontStyle::Normal,
            },
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = build_marked_runs(5, Some(0..10), base.clone(), gpui::black());
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len, 5);
        assert!(runs[0].underline.is_some());

        let runs = build_marked_runs(5, Some(2..4), base, gpui::black());
        assert_eq!(
            runs.iter()
                .map(|r| (r.len, r.underline.is_some()))
                .collect::<Vec<_>>(),
            vec![(2, false), (2, true), (1, false)]
        );
    }

    #[gpui::test]
    fn a_dated_title_keeps_the_caret_and_edits_in_the_typed_text(cx: &mut gpui::TestAppContext) {
        let last_row_start = |input: &TextInput| {
            let (range, _, line) = &input.rows[0];
            editable_visual_rows(line, range.len())
                .last()
                .unwrap()
                .bytes
                .start
        };
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).multiline();
            field.set_text("Design sync".into(), cx);
            field.set_title_date(Some(TitleDate {
                title: "Design sync".into(),
                date: "Dec 28, 2026".into(),
            }));
            field
        });
        cx.simulate_resize(size(px(120.), px(200.)));
        cx.refresh().unwrap();
        let end = input.update_in(cx, |input, window, cx| {
            input.focus.focus(window, cx);
            assert!(input.dated_text().ends_with("28,\u{a0}2026"));
            assert!(wrapped_visual_rows(&input.rows[0].2).len() > 1);
            let bounds = input.viewport_bounds.unwrap();
            point(bounds.right() - px(2.), bounds.bottom() - px(2.))
        });
        cx.simulate_click(end, gpui::Modifiers::none());
        input.update_in(cx, |input, window, cx| {
            assert_eq!(input.buffer.cursor, 11);
            input.focus_at_pixel_width(px(0.), window, cx);
            assert_eq!(input.buffer.cursor, last_row_start(input));
            input.buffer.move_to(11, false);
            assert_eq!(input.vertical_target(false), None);
            let (range, _, line) = &input.rows[0];
            let last = editable_visual_rows(line, range.len()).pop().unwrap();
            assert_eq!(last.end_x, line.unwrapped_layout.x_for_index(range.len()));
        });
        for keys in ["down", "end", "up", "secondary-a", "right"] {
            cx.simulate_keystrokes(keys);
            cx.refresh().unwrap();
        }
        cx.simulate_input("!");
        input.read_with(cx, |input, _| {
            assert_eq!(input.buffer.text, "Design sync!");
            assert_eq!(input.dated_text(), "Design sync!");
        });
    }

    #[gpui::test]
    fn the_input_method_follows_the_caret_and_each_return_of_focus(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        for multiline in [false, true] {
            let (input, cx) = cx.add_window_view(|_, cx| {
                let mut field = TextInput::new("", cx);
                field.multiline = multiline;
                field.set_text("synthetic title".into(), cx);
                field
            });
            let reports = |cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx)
                })
            };
            cx.update(|window, _| window.activate_window());
            cx.run_until_parked();
            assert_eq!(reports(cx), 0, "unfocused, multiline {multiline}");
            let focus = input.read_with(cx, |input, _| input.focus.clone());
            for step in ["focus", "return"] {
                cx.update(|window, cx| focus.focus(window, cx));
                assert_eq!(reports(cx), 1, "{step}, multiline {multiline}");
                assert_eq!(reports(cx), 0, "still after {step}, multiline {multiline}");
                cx.update(|window, cx| window.blur(cx));
                assert_eq!(reports(cx), 0, "blur, multiline {multiline}");
            }
            cx.update(|window, cx| focus.focus(window, cx));
            reports(cx);
            input.update(cx, |input, cx| {
                input.buffer.move_to(3, false);
                cx.notify();
            });
            assert_eq!(reports(cx), 1, "move, multiline {multiline}");
        }
    }

    #[gpui::test]
    fn erasing_a_composing_letter_gives_the_keys_back_and_keeps_undo_steps(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (input, cx) = cx.add_window_view(|_, cx| TextInput::new("", cx));
        let mark = |cx: &mut gpui::VisualTestContext, text: &str| {
            input.update_in(cx, |input, window, cx| {
                input.replace_and_mark_text_in_range(None, text, None, window, cx);
            });
        };
        let text = |cx: &mut gpui::VisualTestContext| {
            input.read_with(cx, |input, _| input.buffer.text.clone())
        };
        input.update(cx, |input, cx| input.set_text("abc".into(), cx));
        cx.update(|window, cx| {
            input.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });

        mark(cx, "ㅎ");
        mark(cx, "");
        cx.simulate_keystrokes("backspace");
        assert_eq!(text(cx), "ab");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(cx), "abc");

        cx.simulate_keystrokes("shift-left shift-left");
        for text in ["", "ㅎ", "한", "", ""] {
            mark(cx, text);
        }
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "한", window, cx);
        });
        assert_eq!(text(cx), "a한");
        cx.simulate_keystrokes("secondary-z");
        mark(cx, "");
        assert_eq!(text(cx), "abc");

        mark(cx, "ㅎ");
        mark(cx, "");
        let bounds = input.read_with(cx, |input, _| input.layout.as_ref().unwrap().0);
        for x in [bounds.left(), bounds.right()] {
            cx.simulate_click(point(x, bounds.center().y), gpui::Modifiers::none());
        }
        mark(cx, "한");
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "한", window, cx);
        });
        assert_eq!(text(cx), "a한");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(cx), "a");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(cx), "abc");

        mark(cx, "ㅎ");
        mark(cx, "");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(cx), "abc");
    }

    #[gpui::test]
    fn the_input_method_stays_on_the_visible_caret_row(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).multiline().rows(1, Some(2));
            field.set_text("synthetic words ".repeat(20), cx);
            field
        });
        cx.simulate_resize(size(px(240.), px(300.)));
        let reports = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx)
            })
        };
        let position = |cx: &mut gpui::VisualTestContext| {
            input.update_in(cx, |input, window, cx| {
                let head = input.buffer.utf16(input.buffer.cursor);
                input
                    .bounds_for_range(head..head, Bounds::default(), window, cx)
                    .unwrap()
            })
        };
        let scroll = |cx: &mut gpui::VisualTestContext, y| {
            input.update(cx, |input, cx| {
                input.scroll_y = y;
                cx.notify();
            });
        };
        cx.update(|window, cx| {
            window.activate_window();
            input.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        input.update(cx, |input, _| input.buffer.move_to(0, false));
        scroll(cx, px(0.));
        reports(cx);
        let start = position(cx);
        cx.simulate_keystrokes("end");
        assert_eq!(reports(cx), 1);
        let end = position(cx);
        assert_eq!(end.top(), start.top());
        assert!(end.left() > start.left());

        scroll(cx, px(100.));
        assert_eq!(reports(cx), 0);
        scroll(cx, px(0.));
        assert_eq!(reports(cx), 1);
        assert_eq!(position(cx), end);
    }

    #[gpui::test]
    fn shift_arrows_select_to_the_edges_of_a_wrapped_note_title(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let text = "A long title that wraps over several visual rows in a narrow note";
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).breadcrumb().multiline();
            field.set_text(text.into(), cx);
            field
        });
        cx.simulate_resize(gpui::size(px(180.), px(320.)));
        cx.update(|window, cx| {
            window.activate_window();
            input.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        let end = text.len();
        for (start, key, expected) in [(3, "shift-up", 0..3), (end - 2, "shift-down", end - 2..end)]
        {
            input.update(cx, |field, _| field.buffer.move_to(start, false));
            cx.simulate_keystrokes(key);
            assert_eq!(
                input.read_with(cx, |field, _| field.buffer.selection()),
                expected
            );
        }
    }

    struct Padded(Entity<TextInput>);

    impl Render for Padded {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().p(px(50.)).child(self.0.clone())
        }
    }

    #[gpui::test]
    fn a_note_title_has_room_for_marks_only_past_its_first_and_last_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        let input = cx.new(|cx| {
            TextInput::new("", cx)
                .inline()
                .breadcrumb()
                .multiline()
                .rows(1, Some(2))
        });
        let (_, cx) = cx.add_window_view(|_, _| Padded(input.clone()));
        cx.update(|window, cx| input.focus_handle(cx).focus(window, cx));
        for (text, scroll_y, room) in [
            ("One", 0., (true, true)),
            ("One\nTwo\nThree\nFour", 0., (true, false)),
            ("One\nTwo\nThree\nFour", 20., (false, false)),
            ("One\nTwo\nThree\nFour", 1000., (false, true)),
        ] {
            input.update(cx, |input, cx| {
                input.set_text(text.into(), cx);
                input.buffer.move_to(0, false);
                input.buffer.move_to(text.len(), true);
                input.reveal = false;
                input.scroll_y = px(scroll_y);
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let title = input.read_with(cx, |input, _| input.viewport_bounds.unwrap());
            let mask = cx.update(|window, _| {
                window.painted_quads()[0]
                    .content_mask
                    .bounds
                    .map(|length| px(length.as_f32() / window.scale_factor()))
            });
            assert_eq!(
                (mask.top() < title.top(), mask.bottom() > title.bottom()),
                room,
                "{text:?} scrolled by {scroll_y}"
            );
        }
    }

    #[gpui::test]
    fn a_one_line_field_has_room_for_marks_only_past_the_ends_of_its_text(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let input = cx.new(|cx| TextInput::new("", cx).inline());
        let (_, cx) = cx.add_window_view(|_, _| Padded(input.clone()));
        cx.simulate_resize(size(px(300.), px(200.)));
        cx.update(|window, cx| input.focus_handle(cx).focus(window, cx));
        let long = "a long name that scrolls ".repeat(8);
        for (text, cursor, past) in [
            ("Name", 4, (true, true)),
            (long.as_str(), 0, (true, false)),
            (long.as_str(), long.len() / 2, (false, false)),
            (long.as_str(), long.len(), (false, true)),
            ("Name", 0, (true, true)),
        ] {
            input.update(cx, |input, cx| {
                input.set_text(text.into(), cx);
                input.buffer.anchor = if cursor == 0 { text.len() } else { 0 };
                input.buffer.cursor = cursor;
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let line = input.read_with(cx, |input, _| {
                let (line, _) = input.layout.as_ref().unwrap();
                Bounds::new(point(line.left() + input.scroll, line.top()), line.size)
            });
            let mask = cx.update(|window, _| {
                window.painted_quads()[0]
                    .content_mask
                    .bounds
                    .map(|length| px(length.as_f32() / window.scale_factor()))
            });
            assert!(mask.top() < line.top() && mask.bottom() > line.bottom());
            assert_eq!(
                (mask.left() < line.left(), mask.right() > line.right()),
                past,
                "{text:?} at {cursor}"
            );
        }
    }

    #[gpui::test]
    fn multiline_vertical_navigation_crosses_paragraph_gap_and_preserves_preferred_x(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).multiline().paragraph_gap(px(16.));
            field.set_text("hello world\nx\nhello world".into(), cx);
            field
        });
        input.update_in(cx, |this, window, cx| {
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let line_height = px(20.);
            let text = this.buffer.text.clone();
            let run = TextRun {
                len: text.len(),
                font: style.font(),
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let single = window.text_system().shape_line(
                "hello ".into(),
                font_size,
                &[TextRun {
                    len: 6,
                    ..run.clone()
                }],
                None,
            );
            let wrap_width = (single.width + px(2.)).max(px(20.));
            let lines = window
                .text_system()
                .shape_text(text.into(), font_size, &[run], Some(wrap_width), None)
                .unwrap();
            assert_eq!(lines.len(), 3);
            assert!(
                wrapped_visual_rows(&lines[0]).len() >= 2,
                "first paragraph should wrap into at least two visual rows"
            );
            this.line_height = line_height;
            let mut start = 0usize;
            let mut top = px(0.);
            this.rows = lines
                .into_iter()
                .map(|line| {
                    let range = start..start + line.len();
                    start = range.end + 1;
                    let height = line.size(line_height).height.max(line_height);
                    let entry = (range, point(px(0.), top), line);
                    top += height + this.paragraph_gap;
                    entry
                })
                .collect();

            this.buffer.move_to(4, false);
            let (row1_next, wrap_end) = this.vertical_target(false).unwrap();
            assert!(
                row1_next > 4 && row1_next <= 11,
                "expected step to wrapped row 1, got {row1_next}"
            );
            this.buffer.move_to(row1_next, false);
            this.wrap_end = wrap_end;

            let (para2_pos, wrap_end) = this.vertical_target(false).unwrap();
            assert!(
                (12..=13).contains(&para2_pos),
                "expected caret in short paragraph 2, got {para2_pos}"
            );
            this.buffer.move_to(para2_pos, false);
            this.wrap_end = wrap_end;

            let (para3_pos, _) = this.vertical_target(false).unwrap();
            assert_eq!(para3_pos, 18);
            this.buffer.move_to(para3_pos, false);

            let (up1, _) = this.vertical_target(true).unwrap();
            assert!((12..=13).contains(&up1));
            this.buffer.move_to(up1, false);
            let (up2, _) = this.vertical_target(true).unwrap();
            assert!(up2 <= 11);
            cx.notify();
        });
    }

    #[gpui::test]
    fn accesskit_selection_and_value_actions_update_input_buffer(cx: &mut gpui::TestAppContext) {
        use crate::ui::a11y::TestA11ySink;

        cx.update(crate::ui::theme::UiFonts::init);
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).label("Notes");
            field.set_text("hello world".into(), cx);
            field
        });
        cx.refresh().unwrap();

        let rect = to_accesskit_rect(
            Bounds::new(point(px(10.), px(20.)), size(px(50.), px(15.))),
            2.0,
        );
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (20.0, 40.0, 120.0, 70.0)
        );

        input.update_in(cx, |this, window, cx| {
            let mut sink = TestA11ySink::new(Role::TextInput);
            let spans = emit_input_a11y_runs(
                &mut sink,
                &this.buffer.text,
                Some((0, 0)),
                false,
                false,
                &this.a11y_layout.borrow(),
            );
            sink.assert_valid_tree();
            assert_eq!(spans.len(), 1);
            let emitted_run_id = spans[0].id;
            assert_eq!(sink.parent.children(), &[emitted_run_id]);
            assert_eq!(
                resolve_a11y_position(
                    &spans,
                    accesskit::TextPosition {
                        node: emitted_run_id,
                        character_index: 6,
                    }
                ),
                Some(6)
            );
            *this.a11y_runs.borrow_mut() = spans;
            this.apply_a11y_selection(
                accesskit::TextSelection {
                    anchor: accesskit::TextPosition {
                        node: emitted_run_id,
                        character_index: 6,
                    },
                    focus: accesskit::TextPosition {
                        node: emitted_run_id,
                        character_index: 11,
                    },
                },
                cx,
            );
            assert_eq!(this.buffer.selection(), 6..11);
            this.replace_text_in_range(None, "GPUI", window, cx);
            assert_eq!(this.buffer.text, "hello GPUI");
            let end = this.buffer.utf16(this.buffer.text.len());
            this.replace_text_in_range(Some(0..end), "replaced", window, cx);
            assert_eq!(this.buffer.text, "replaced");
        });

        let (multi, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).multiline().rows(3, Some(5));
            field.set_text("a\n".into(), cx);
            field
        });
        cx.refresh().unwrap();
        multi.update(cx, |this, _| {
            let mut sink = TestA11ySink::new(Role::MultilineTextInput);
            let spans = emit_input_a11y_runs(
                &mut sink,
                &this.buffer.text,
                Some((2, 2)),
                false,
                true,
                &this.a11y_layout.borrow(),
            );
            sink.assert_valid_tree();
            let empty_at_end: Vec<_> = spans
                .iter()
                .filter(|span| span.byte_start == 2 && span.char_lengths.is_empty())
                .collect();
            assert_eq!(
                empty_at_end.len(),
                1,
                "trailing newline must emit exactly one empty run, got {spans:?}"
            );
            assert_eq!(
                sink.parent.text_selection().unwrap().focus.node,
                empty_at_end[0].id
            );
        });

        multi.update(cx, |this, cx| {
            this.set_text("hello world".into(), cx);
            let row0 = accesskit::NodeId(10);
            let row1 = accesskit::NodeId(11);
            *this.a11y_runs.borrow_mut() = vec![
                A11yRunSpan {
                    id: row0,
                    byte_start: 0,
                    char_lengths: vec![1; 6],
                    soft_wrap_end: true,
                },
                A11yRunSpan {
                    id: row1,
                    byte_start: 6,
                    char_lengths: vec![1; 5],
                    soft_wrap_end: false,
                },
            ];
            let end_of_row0 = accesskit::TextPosition {
                node: row0,
                character_index: 6,
            };
            this.apply_a11y_selection(
                accesskit::TextSelection {
                    anchor: end_of_row0,
                    focus: end_of_row0,
                },
                cx,
            );
            assert_eq!(this.buffer.cursor, 6);
            assert!(this.wrap_end);
            let start_of_row1 = accesskit::TextPosition {
                node: row1,
                character_index: 0,
            };
            this.apply_a11y_selection(
                accesskit::TextSelection {
                    anchor: start_of_row1,
                    focus: start_of_row1,
                },
                cx,
            );
            assert_eq!(this.buffer.cursor, 6);
            assert!(!this.wrap_end);
        });
    }

    #[gpui::test]
    fn multiline_drag_scroll_continues_outside_bounds_until_release(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let text = (1..=20)
            .map(|i| format!("line {i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (input, cx) = cx.add_window_view(|_, cx| {
            let mut field = TextInput::new("", cx).multiline().rows(3, Some(3));
            field.set_text(text.clone(), cx);
            field
        });
        cx.refresh().unwrap();

        let (start_pt, below_pt) = input.read_with(cx, |this, _| {
            let bounds = this.viewport_bounds.expect("viewport bounds");
            (
                point(bounds.left() + px(8.), bounds.top() + px(8.)),
                point(bounds.left() + px(8.), bounds.bottom() + px(30.)),
            )
        });
        cx.simulate_mouse_down(start_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(below_pt, MouseButton::Left, gpui::Modifiers::none());
        let after_first_move = input.read_with(cx, |this, _| this.scroll_y);
        assert!(after_first_move > px(0.));

        cx.executor()
            .advance_clock(std::time::Duration::from_millis(120));
        cx.run_until_parked();
        let after_hold = input.read_with(cx, |this, _| (this.scroll_y, this.buffer.cursor));
        assert!(
            after_hold.0 > after_first_move,
            "expected scroll_y to keep advancing while held outside bounds: {after_hold:?} vs {after_first_move:?}"
        );

        cx.simulate_mouse_up(below_pt, MouseButton::Left, gpui::Modifiers::none());
        let at_release = input.read_with(cx, |this, _| this.scroll_y);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(120));
        cx.run_until_parked();
        assert_eq!(input.read_with(cx, |this, _| this.scroll_y), at_release);
    }

    #[test]
    fn line_x_lookup_matches_x_for_index_across_multibyte_ligatures_and_wrapped_rows() {
        let text = "a界😀 fix 世🌍";
        let bytes_fix = text.find("fix").unwrap();
        let bytes_world = text.find('世').unwrap();
        let mut glyphs = Vec::new();
        let mut x = 0.0f32;
        for (byte_ix, ch) in text.char_indices() {
            if byte_ix == bytes_fix + 1 {
                continue;
            }
            glyphs.push(ShapedGlyph {
                id: gpui::GlyphId(byte_ix as u32),
                position: point(px(x), px(0.)),
                index: byte_ix,
                is_emoji: ch == '😀' || ch == '🌍',
            });
            if ch == '界' {
                glyphs.push(ShapedGlyph {
                    id: gpui::GlyphId(999),
                    position: point(px(x + 2.0), px(0.)),
                    index: byte_ix,
                    is_emoji: false,
                });
            }
            x += if ch.is_ascii() { 8.0 } else { 14.0 };
        }
        let wrap_boundaries = [bytes_fix, bytes_world]
            .into_iter()
            .map(|byte| WrapBoundary {
                run_ix: 0,
                glyph_ix: glyphs
                    .iter()
                    .position(|g| g.index == byte)
                    .expect("wrap boundary glyph"),
            })
            .collect();
        let layout = WrappedLineLayout {
            unwrapped_layout: Arc::new(LineLayout {
                font_size: px(14.),
                width: px(x),
                ascent: px(12.),
                descent: px(-4.),
                runs: vec![ShapedRun {
                    font_id: gpui::FontId(0),
                    glyphs,
                }],
                len: text.len(),
            }),
            wrap_boundaries,
            wrap_width: Some(px(50.)),
        };

        let lookup = LineXLookup::new(&layout.unwrapped_layout);
        for byte in 0..=text.len() + 2 {
            assert_eq!(
                lookup.x_for_index(byte),
                layout.unwrapped_layout.x_for_index(byte),
                "mismatch at byte {byte}"
            );
        }
        let rows = wrapped_visual_rows(&layout);
        assert_eq!(rows.len(), 3);
        for row in &rows {
            for byte in row.bytes.start..=row.bytes.end {
                assert_eq!(
                    lookup.visual_row_x(row, byte),
                    visual_row_x(&layout, row, byte),
                    "visual_row_x mismatch on row {} at byte {byte}",
                    row.row_ix
                );
            }
        }
    }

    struct Page(Entity<TextInput>, Pixels, gpui::ScrollHandle);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("page")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.2)
                .line_height(self.1)
                .child(div().pt(px(100.)).child(self.0.clone()))
                .child(div().h(px(1000.)))
        }
    }

    #[gpui::test]
    fn scrolling_over_an_input_moves_the_page_unless_the_input_has_more_text(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        for (scale, line_height, text, overflow) in [
            (3., 35., "One line", 0.),
            (1.25, 24., "One\nTwo\nThree\nFour", 0.),
            (1.5 * 1.1, 20., "One line", 0.),
            (3., 35., "One\nTwo\nThree\nFour\nFive\nSix", 70.),
        ] {
            let input = cx.new(|cx| {
                let mut input = TextInput::new("", cx).inline().multiline().rows(1, Some(4));
                input.set_text(text.into(), cx);
                input
            });
            let page = gpui::ScrollHandle::new();
            let (_, cx) =
                cx.add_window_view(|_, _| Page(input.clone(), px(line_height), page.clone()));
            cx.simulate_resize(size(px(300.), px(300.)));
            cx.simulate_scale_factor_change(scale);
            let mut scroll = |delta: f32| {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                let position = input.read_with(cx, |input, _| input.viewport_bounds.unwrap());
                cx.simulate_event(ScrollEvent {
                    position: position.center(),
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-delta))),
                    ..Default::default()
                });
                (
                    page.offset().y,
                    input.read_with(cx, |input, _| input.scroll_y),
                )
            };
            if overflow > 0. {
                assert_eq!(scroll(1.), (px(0.), px(1.)));
                assert_eq!(scroll(overflow), (px(0.), px(overflow)));
            }
            let mut before = px(0.);
            for _ in 0..(90. * scale) as usize {
                let (after, _) = scroll(1. / scale);
                assert!(after < before, "{text:?} at {scale}x stopped at {before:?}");
                before = after;
            }
        }
    }
}
