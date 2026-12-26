use std::{
    borrow::Cow,
    sync::{Arc, RwLock},
};

use gpui::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, Hsla, LineLayout,
    MissingGlyphSink, Pixels, PlatformTextSystem, RenderGlyphParams, Result, Size,
    TextRenderingMode, TextSystem, font,
};

use super::theme::{heading_font, sans_family};

pub(crate) fn needs_sans(text: &str) -> bool {
    text.contains(|letter| {
        matches!(
            letter,
            '\u{590}'..='\u{109f}'
                | '\u{1780}'..='\u{17ff}'
                | '\u{1ea4}'..='\u{1eb7}'
                | '\u{1ebe}'..='\u{1ec7}'
                | '\u{1ed0}'..='\u{1ee3}'
                | '\u{1ee8}'..='\u{1ef1}'
                | '\u{fb1d}'..='\u{fdff}'
                | '\u{fe70}'..='\u{fefc}'
        )
    })
}

pub fn text_system(native: Arc<dyn PlatformTextSystem>) -> Arc<dyn PlatformTextSystem> {
    if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        Arc::new(SansHeadings {
            native,
            fonts: RwLock::default(),
        })
    } else {
        native
    }
}

struct SansHeadings {
    native: Arc<dyn PlatformTextSystem>,
    fonts: RwLock<Option<HeadingFonts>>,
}

#[derive(Clone, Copy)]
struct HeadingFonts {
    heading: FontId,
    sans: FontId,
}

impl SansHeadings {
    fn resolve_fonts(&self) -> Result<HeadingFonts> {
        let sans = sans_family(&TextSystem::new(self.native.clone()));
        Ok(HeadingFonts {
            heading: self.native.font_id(&heading_font())?,
            sans: self.native.font_id(&font(sans))?,
        })
    }
}

impl PlatformTextSystem for SansHeadings {
    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        let fonts = *self.fonts.read().unwrap();
        if let Some(HeadingFonts { heading, sans }) = fonts
            && runs.iter().any(|run| run.font_id == heading)
            && needs_sans(text)
        {
            let mut runs = runs.to_vec();
            for run in runs.iter_mut().filter(|run| run.font_id == heading) {
                run.font_id = sans;
            }
            return self.native.layout_line(text, font_size, &runs);
        }
        self.native.layout_line(text, font_size, runs)
    }

    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.native.add_fonts(fonts)?;
        *self.fonts.write().unwrap() = self.resolve_fonts().ok();
        Ok(())
    }

    fn set_missing_glyph_sink(&self, sink: Option<Arc<dyn MissingGlyphSink>>) {
        self.native.set_missing_glyph_sink(sink)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.native.all_font_names()
    }

    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        self.native.font_id(descriptor)
    }

    fn prewarm_fonts(&self, font_ids: &[FontId]) {
        self.native.prewarm_fonts(font_ids)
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
        self.native.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.native.rasterize_glyph(params, raster_bounds)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.native.recommended_rendering_mode(font_id, font_size)
    }

    fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.native.glyph_dilation_for_color(color)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use gpui::{Font, FontRun, PlatformTextSystem, TextSystem, font, px};

    use crate::ui::theme::{heading_font, sans_family};

    #[test]
    fn headings_use_the_system_sans_only_for_scripts_the_heading_font_breaks() {
        let native = gpui_platform::current_platform(true).text_system();
        let wrapped = super::text_system(native.clone());
        let fonts = TextSystem::new(wrapped.clone());
        let web_font = |path: &str| {
            let catalog = concat!(env!("CARGO_MANIFEST_DIR"), "/../web/public/fonts/catalog");
            let mut bytes = std::fs::read(format!("{catalog}/{path}")).unwrap();
            let axes = bytes.windows(4).position(|tag| tag == b"fvar").unwrap();
            bytes[axes] = b'x';
            bytes.into()
        };
        fonts
            .add_fonts(vec![
                include_bytes!("../../assets/fonts/GeistMono-Medium.ttf").into(),
                web_font("notoserifdevanagari/NotoSerifDevanagari[wdth,wght].ttf"),
                web_font("notosans/NotoSans[wdth,wght].ttf"),
            ])
            .unwrap();
        let shape = |text: &str, font: &Font, system: &dyn PlatformTextSystem| {
            let run = FontRun {
                len: text.len(),
                font_id: fonts.resolve_font(font),
            };
            let line = system.layout_line(text, px(15.), &[run]);
            let glyphs = line.runs.into_iter().flat_map(|run| {
                let glyphs = run.glyphs.into_iter();
                glyphs.map(move |glyph| (run.font_id, glyph.id, glyph.position))
            });
            glyphs.collect::<Vec<_>>()
        };
        let sans = font(sans_family(&fonts));
        let serif = font("Noto Serif Devanagari");

        for text in [
            "आपकी इनसाइट",
            "तुमच्या इनसाइट्स",
            "Ananya त्रिपाठी 2",
            "Quy trình tự động",
            "Cần",
        ] {
            let heading = shape(text, &heading_font(), &*wrapped);
            assert_eq!(heading, shape(text, &sans, &*native), "{text}");
            assert_ne!(heading, shape(text, &heading_font(), &*native), "{text}");
            assert_eq!(
                shape(text, &serif, &*wrapped),
                shape(text, &serif, &*native),
                "{text}"
            );
        }
        for text in ["Your insights", "Ваша аналитика", "Của bạn", "내 인사이트"]
        {
            assert_eq!(
                shape(text, &heading_font(), &*wrapped),
                shape(text, &heading_font(), &*native),
                "{text}"
            );
        }
    }
}
