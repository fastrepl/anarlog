use std::sync::{Arc, Mutex};

use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, IntoElement, ParentElement, Point,
    Render, ScaledPixels, Styled, Window, div, px, size,
};

#[derive(Clone, Debug)]
pub(crate) struct Glyph {
    bounds: Bounds<ScaledPixels>,
    clip: Bounds<ScaledPixels>,
}

impl Glyph {
    pub fn is_cut_off(&self) -> bool {
        self.bounds.top() < self.clip.top() || self.bounds.bottom() > self.clip.bottom()
    }
}

pub(crate) struct GlyphWindow {
    pub cx: gpui::HeadlessAppContext,
    drawn: Arc<Mutex<Vec<Glyph>>>,
}

impl GlyphWindow {
    pub fn new() -> Self {
        let fonts = gpui_platform::current_platform(true).text_system();
        let catalog = concat!(env!("CARGO_MANIFEST_DIR"), "/../web/public/fonts/catalog");
        for path in [
            "notosans/NotoSans[wdth,wght].ttf",
            "notoseriftibetan/NotoSerifTibetan[wght].ttf",
        ] {
            let font = std::fs::read(format!("{catalog}/{path}")).unwrap();
            fonts.add_fonts(vec![font.into()]).unwrap();
        }
        let drawn = Arc::new(Mutex::new(Vec::new()));
        let glyphs = drawn.clone();
        let mut cx = gpui::HeadlessAppContext::with_platform(fonts, Arc::new(()), move || {
            Ok(Some(Box::new(GlyphRenderer(glyphs.clone()))))
        });
        cx.update(crate::ui::theme::UiFonts::init);
        Self { cx, drawn }
    }

    pub fn open<V: Render>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
    ) -> (AnyWindowHandle, Entity<V>) {
        let mut view = None;
        let window = self
            .cx
            .open_window(size(px(500.), px(300.)), |window, cx| {
                let built = build(window, cx);
                view = Some(built.clone());
                cx.new(|_| GlyphHost(built))
            })
            .unwrap();
        (window.into(), view.unwrap())
    }

    pub fn draw(&mut self, window: AnyWindowHandle) -> Vec<Glyph> {
        self.cx
            .update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        self.cx.capture_screenshot(window).unwrap();
        self.drawn.lock().unwrap().clone()
    }
}

struct GlyphHost<V>(Entity<V>);

impl<V: Render> Render for GlyphHost<V> {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .font_family("Noto Sans")
            .child(self.0.clone())
    }
}

struct GlyphRenderer(Arc<Mutex<Vec<Glyph>>>);

impl gpui::PlatformHeadlessRenderer for GlyphRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &gpui::Scene,
        _: gpui::Size<gpui::DevicePixels>,
    ) -> gpui::Result<image::RgbaImage> {
        let grayscale = scene.monochrome_sprites.iter().map(|sprite| Glyph {
            bounds: sprite.bounds,
            clip: sprite.content_mask.bounds,
        });
        let subpixel = scene.subpixel_sprites.iter().map(|sprite| Glyph {
            bounds: sprite.bounds,
            clip: sprite.content_mask.bounds,
        });
        *self.0.lock().unwrap() = grayscale.chain(subpixel).collect();
        Ok(image::RgbaImage::new(1, 1))
    }

    fn render_scene(
        &mut self,
        _: &gpui::Scene,
        _: gpui::Size<gpui::DevicePixels>,
    ) -> gpui::Result<()> {
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        Arc::new(GlyphSizes)
    }
}

struct GlyphSizes;

impl gpui::PlatformAtlas for GlyphSizes {
    fn get_or_insert_with<'a>(
        &self,
        _: gpui::AtlasKey,
        build: &mut dyn FnMut() -> gpui::Result<
            Option<(gpui::Size<gpui::DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> gpui::Result<Option<gpui::AtlasTile>> {
        Ok(build()?.map(|(size, _)| gpui::AtlasTile {
            texture_id: gpui::AtlasTextureId {
                index: 0,
                kind: gpui::AtlasTextureKind::Monochrome,
            },
            tile_id: gpui::TileId(0),
            padding: 0,
            bounds: Bounds::new(Point::default(), size),
        }))
    }

    fn remove(&self, _: &gpui::AtlasKey) {}
}
