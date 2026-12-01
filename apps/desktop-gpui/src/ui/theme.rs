use gpui::{
    App, FontStyle, FontWeight, Global, SharedString, TextSystem, Window, WindowAppearance, font,
};

include!(concat!(env!("OUT_DIR"), "/tokens.rs"));

/// The primary accent (Tailwind blue-500) for non-recording highlights such as the dictation
/// pill's waveform. Recording indicators keep their own red.
pub const ACCENT_PRIMARY: u32 = 0x3b82f6;

/// Semantic corner radii calibrated for native desktop chrome (aligned with `--radius: 0.5rem`).
pub mod radius {
    use gpui::{Background, Bounds, Corners, PaintQuad, Pixels, Size, fill, px};

    /// Tiny accents such as micro-indicators and compact stop glyphs.
    pub const XS: Pixels = px(2.);
    /// Keycap hints, tiny badges/chips, checkboxes, inline code/tags, tiny icon hovers.
    pub const SM: Pixels = px(4.);
    /// Buttons, text inputs, menu items, sidebar list items, segmented control items.
    pub const MD: Pixels = px(6.);
    /// Segmented control tracks, chat composer, callouts/banners, code blocks, tables, cards, popovers/menus, floating bars.
    pub const LG: Pixels = px(8.);
    /// Toast notification cards, modals/dialogs/overlays, major floating panels.
    pub const XL: Pixels = px(12.);
    /// Circular indicators, radio dots, pill badges, status dots, circular buttons, avatars.
    pub const FULL: Pixels = px(9999.);

    /// Clamps a uniform radius to half the quad's shorter side for raw `Window::paint_quad`
    /// calls, which do not clamp `corner_radii` automatically.
    pub fn clamped_quad_radii(radius: Pixels, size: Size<Pixels>) -> Corners<Pixels> {
        let bounded = gpui::size(size.width.max(px(0.)), size.height.max(px(0.)));
        Corners::from(radius.max(px(0.))).clamp_radii_for_quad_size(bounded)
    }

    /// Builds a filled pill or circular quad with corner radii clamped to its bounds.
    pub fn pill_fill(bounds: Bounds<Pixels>, background: impl Into<Background>) -> PaintQuad {
        PaintQuad {
            corner_radii: clamped_quad_radii(FULL, bounds.size),
            ..fill(bounds, background)
        }
    }
}

/// Tailwind's `font-medium`. font-kit reads San Francisco's Medium face as weight 530, so a
/// 500 request would fall back to Regular there.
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

impl UiFonts {
    pub fn init(cx: &mut App) {
        // Shipping's `system-ui` and `ui-monospace` are San Francisco and SF Mono. Core Text
        // resolves these private names, but they are absent from the listed families.
        let fonts = if cfg!(target_os = "macos") {
            Self {
                sans: ".SystemUIFont".into(),
                mono: ".AppleSystemUIFontMonospaced".into(),
            }
        } else {
            let text_system = cx.text_system();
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

pub fn is_dark(window: &Window) -> bool {
    matches!(
        window.appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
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

    use super::radius;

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
