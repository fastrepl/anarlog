use std::{cell::RefCell, rc::Rc};

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, ShapedLine, SharedString, Style, TextStyle,
    Window, point, px, size,
};
use unicode_segmentation::UnicodeSegmentation;

const RTL_EMBEDDING: char = '\u{202b}';
const POP_FORMATTING: char = '\u{202c}';

pub fn wrapped_text(text: impl Into<SharedString>) -> AnyElement {
    let text = text.into();
    if text
        .chars()
        .any(|character| matches!(character, '\u{590}'..='\u{8ff}'))
    {
        RtlText { text }.into_any_element()
    } else {
        text.into_any_element()
    }
}

fn row_end(text: &str, fits: impl Fn(&str) -> bool) -> usize {
    let fits = |end: &usize| fits(&text[..*end]);
    let words = text
        .match_indices(' ')
        .map(|(index, _)| index)
        .chain([text.len()]);
    let graphemes = || {
        text.grapheme_indices(true)
            .map(|(index, grapheme)| index + grapheme.len())
    };
    words
        .take_while(fits)
        .last()
        .or_else(|| graphemes().take_while(fits).last())
        .or_else(|| graphemes().next())
        .unwrap_or(text.len())
}

fn rows(text: &str, width: Option<Pixels>, style: &TextStyle, window: &Window) -> Vec<ShapedLine> {
    let font_size = style.font_size.to_pixels(window.rem_size());
    let shape = |row: &str| {
        let row = format!("{RTL_EMBEDDING}{row}{POP_FORMATTING}");
        let run = style.to_run(row.len());
        window
            .text_system()
            .shape_line(row.into(), font_size, &[run], None)
    };
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        loop {
            let end = width.map_or(rest.len(), |width| {
                row_end(rest, |row| shape(row).width() <= width)
            });
            rows.push(shape(rest[..end].trim_end()));
            rest = rest[end..].trim_start();
            if rest.is_empty() {
                break;
            }
        }
    }
    rows
}

struct RtlText {
    text: SharedString,
}

impl Element for RtlText {
    type RequestLayoutState = Rc<RefCell<Vec<ShapedLine>>>;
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
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text = self.text.clone();
        let shaped = Self::RequestLayoutState::default();
        let measured = shaped.clone();
        let style = window.text_style();
        let line_height = window.line_height();
        let layout =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let rows = rows(&text, width, &style, window);
                let widest = rows.iter().map(|row| row.width()).fold(px(0.), Pixels::max);
                let size = size(widest.ceil(), line_height * rows.len() as f32);
                measured.replace(rows);
                size
            });
        (layout, shaped)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        shaped: &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let align = window.text_style().text_align;
        let line_height = window.line_height();
        for (index, row) in shaped.borrow().iter().enumerate() {
            let origin = point(bounds.left(), bounds.top() + line_height * index as f32);
            crate::log_err!(row.paint(
                origin,
                line_height,
                align,
                Some(bounds.size.width),
                window,
                cx,
            ));
        }
    }
}
