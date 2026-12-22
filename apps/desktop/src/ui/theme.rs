use std::sync::OnceLock;

use gpui::{
    App, FontStyle, FontWeight, Global, SharedString, TextSystem, Window, WindowAppearance, font,
};

include!(concat!(env!("OUT_DIR"), "/tokens.rs"));

pub mod radius {
    use gpui::{Background, Bounds, Corners, PaintQuad, Pixels, Size, fill, px};

    pub const XS: Pixels = px(2.);
    pub const SM: Pixels = px(4.);
    pub const MD: Pixels = px(6.);
    pub const LG: Pixels = px(8.);
    pub const XL: Pixels = px(12.);
    pub const FULL: Pixels = px(9999.);
    pub const GROUP: Pixels = px(32.);
    pub const WRAPPING_FIELD: Pixels = px(20.);
    pub const FLOATING: Pixels = px(20.);
    pub const SMOOTHING: f32 = 0.6;

    pub fn nested(outer: Pixels, inset: Pixels) -> Pixels {
        (outer - inset).max(SM)
    }

    pub fn clamped_quad_radii(radius: Pixels, size: Size<Pixels>) -> Corners<Pixels> {
        let bounded = gpui::size(size.width.max(px(0.)), size.height.max(px(0.)));
        Corners::from(radius.max(px(0.))).clamp_radii_for_quad_size(bounded)
    }

    pub fn pill_fill(bounds: Bounds<Pixels>, background: impl Into<Background>) -> PaintQuad {
        PaintQuad {
            corner_radii: clamped_quad_radii(FULL, bounds.size),
            corner_smoothing: SMOOTHING,
            ..fill(bounds, background)
        }
    }
}

pub mod inset {
    use gpui::{Pixels, px};

    pub const MENU: Pixels = px(4.);
}

pub const MEDIUM: FontWeight = FontWeight(if cfg!(target_os = "macos") {
    530.
} else {
    500.
});

pub struct UiFonts {
    sans: SharedString,
    mono: SharedString,
}

impl Global for UiFonts {}

static SANS: OnceLock<SharedString> = OnceLock::new();

impl UiFonts {
    pub fn init(cx: &mut App) {
        let text_system = cx.text_system();
        let heading = include_bytes!("../../assets/fonts/GeistMono-Medium.ttf");
        if let Err(error) = text_system.add_fonts(vec![std::borrow::Cow::Borrowed(heading)]) {
            tracing::warn!(%error, "could not load the heading font");
        }
        let fonts = if cfg!(target_os = "macos") {
            Self {
                sans: ".SystemUIFont".into(),
                mono: ".AppleSystemUIFontMonospaced".into(),
            }
        } else {
            Self {
                sans: resolve_family(
                    text_system,
                    &[
                        if cfg!(target_os = "windows") {
                            "Segoe UI"
                        } else {
                            "sans-serif"
                        },
                        "Noto Sans",
                        "DejaVu Sans",
                        "Liberation Sans",
                        "Arial",
                    ],
                ),
                mono: resolve_family(
                    text_system,
                    &[
                        "monospace",
                        "Consolas",
                        "DejaVu Sans Mono",
                        "Liberation Mono",
                    ],
                ),
            }
        };
        SANS.get_or_init(|| fonts.sans.clone());
        cx.set_global(fonts);
    }
}

fn resolve_family(text_system: &TextSystem, families: &[&'static str]) -> SharedString {
    let available = text_system.all_font_names();
    for family in families {
        if !available.iter().any(|name| name == family) {
            continue;
        }
        let normal = text_system.resolve_font(&font(*family));
        let mut variant = text_system
            .get_font_for_id(normal)
            .expect("resolved system font");
        variant.style = FontStyle::Normal;
        variant.weight = FontWeight::NORMAL;
        let family = variant.family.clone();
        variant.style = FontStyle::Italic;
        let italic = text_system.resolve_font(&variant);
        variant.weight = FontWeight::BOLD;
        let bold_italic = text_system.resolve_font(&variant);
        variant.style = FontStyle::Normal;
        let bold = text_system.resolve_font(&variant);
        if normal != italic && bold != bold_italic && normal != bold && italic != bold_italic {
            return family;
        }
    }
    let id = text_system.resolve_font(&font(families[0]));
    text_system
        .get_font_for_id(id)
        .expect("resolved system font")
        .family
}

pub fn system_font(cx: &App) -> SharedString {
    cx.global::<UiFonts>().sans.clone()
}

pub fn monospace_font(cx: &App) -> SharedString {
    cx.global::<UiFonts>().mono.clone()
}

pub fn heading_font() -> gpui::Font {
    gpui::Font {
        weight: MEDIUM,
        ..font(heading_family(crate::i18n::active_locale()))
    }
}

fn heading_family(locale: &str) -> SharedString {
    if crate::i18n::is_rtl(locale) {
        SANS.get()
            .cloned()
            .unwrap_or_else(|| ".SystemUIFont".into())
    } else {
        "Geist Mono".into()
    }
}

pub fn is_dark(window: &Window) -> bool {
    matches!(
        window.appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

pub fn text_selection(window: &Window) -> gpui::Hsla {
    if is_dark(window) {
        gpui::rgba(0xf8a9004d).into()
    } else {
        gpui::rgba(0xffb5003d).into()
    }
}

pub fn theme(window: &Window) -> Theme {
    if is_dark(window) {
        Theme::dark()
    } else {
        Theme::light()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, point, px, rgb, size};

    use super::{heading_family, radius};

    #[test]
    fn right_to_left_headings_leave_the_latin_monospace_face() {
        for locale in ["ar", "he", "fa", "ur"] {
            assert_ne!(heading_family(locale), "Geist Mono", "{locale}");
        }
        for locale in ["en", "ko", "ru", "hi"] {
            assert_eq!(heading_family(locale), "Geist Mono", "{locale}");
        }
    }

    #[test]
    fn quad_corner_radii_clamp_to_half_the_shortest_side() {
        for (width, height, expected) in [
            (3., 10., 1.5),
            (2., 20., 1.),
            (4., 4., 2.),
            (1.6, 1.6, 0.8),
            (0., 10., 0.),
        ] {
            let quad = radius::pill_fill(
                Bounds::new(point(px(0.), px(0.)), size(px(width), px(height))),
                rgb(0xffffff),
            );
            let max = px(width.min(height) / 2.);
            assert_eq!(quad.corner_radii.top_left, px(expected));
            assert_eq!(quad.corner_radii.top_right, px(expected));
            assert_eq!(quad.corner_radii.bottom_right, px(expected));
            assert_eq!(quad.corner_radii.bottom_left, px(expected));
            assert!(quad.corner_radii.top_left <= max);
        }

        let chip = radius::clamped_quad_radii(radius::MD, size(px(120.), px(24.)));
        assert_eq!(chip.top_left, radius::MD);

        let thin = radius::clamped_quad_radii(radius::MD, size(px(120.), px(8.)));
        assert_eq!(thin.top_left, px(4.));
    }
}
