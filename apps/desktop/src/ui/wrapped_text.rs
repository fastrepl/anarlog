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

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use std::{
        borrow::Cow,
        collections::HashSet,
        sync::{Arc, Mutex},
    };

    use gpui::{
        AppContext, Context, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId,
        HeadlessAppContext, LineLayout, ParentElement, PlatformTextSystem, Render,
        RenderGlyphParams, Result, Size, Styled, TextRenderingMode, div,
    };

    use super::*;

    struct Recorder {
        native: Arc<dyn PlatformTextSystem>,
        drawn: Mutex<HashSet<(FontId, GlyphId)>>,
    }

    impl PlatformTextSystem for Recorder {
        fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
            self.native.add_fonts(fonts)
        }

        fn all_font_names(&self) -> Vec<String> {
            self.native.all_font_names()
        }

        fn font_id(&self, descriptor: &Font) -> Result<FontId> {
            self.native.font_id(descriptor)
        }

        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            self.native.font_metrics(font_id)
        }

        fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
            self.native.typographic_bounds(font_id, glyph_id)
        }

        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
            self.native.advance(font_id, glyph_id)
        }

        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            self.native.glyph_for_char(font_id, ch)
        }

        fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
            self.drawn
                .lock()
                .unwrap()
                .insert((params.font_id, params.glyph_id));
            self.native.glyph_raster_bounds(params)
        }

        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
            self.native.rasterize_glyph(params, raster_bounds)
        }

        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            self.native.layout_line(text, font_size, runs)
        }

        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            self.native.recommended_rendering_mode(font_id, font_size)
        }
    }

    struct Host<F>(F);

    impl<F: Fn(&mut Window, &mut App) -> AnyElement + 'static> Render for Host<F> {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child((self.0)(window, cx))
        }
    }

    pub(crate) fn assert_drawn_whole(
        text: &str,
        font: impl Fn(&App) -> Font,
        render: impl Fn(&mut Window, &mut App) -> AnyElement + 'static,
    ) {
        let recorder = Arc::new(Recorder {
            native: gpui_platform::current_platform(true).text_system(),
            drawn: Mutex::default(),
        });
        let arabic = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../web/public/fonts/catalog/notosansarabic/NotoSansArabic[wdth,wght].ttf"
        );
        recorder
            .add_fonts(vec![std::fs::read(arabic).unwrap().into()])
            .unwrap();
        let mut cx = HeadlessAppContext::new(recorder.clone());
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_reduce_motion(true);
        });
        let window = cx
            .open_window(size(px(420.), px(500.)), |_, cx| cx.new(|_| Host(render)))
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        let font_id = cx.update(|cx| cx.text_system().resolve_font(&font(cx)));
        let drawn = recorder.drawn.lock().unwrap();
        let missing: Vec<_> = text
            .split(' ')
            .filter(|word| {
                let run = FontRun {
                    len: word.len(),
                    font_id,
                };
                let line = recorder.native.layout_line(word, px(14.), &[run]);
                line.runs.iter().any(|run| {
                    run.glyphs
                        .iter()
                        .any(|glyph| !drawn.contains(&(run.font_id, glyph.id)))
                })
            })
            .collect();
        assert!(missing.is_empty(), "not drawn: {missing:?}");
    }
}
