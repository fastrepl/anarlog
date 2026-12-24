use gpui::{Background, BoxShadow, Styled, linear_color_stop, linear_gradient, point, px, rgb};

use crate::ui::theme::Theme;

pub fn raised<E: Styled>(element: E, colors: Theme) -> E {
    let shadow = |y: f32, blur: f32, alpha: f32| BoxShadow {
        color: gpui::black().opacity(alpha),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    };
    let shadows = if colors.background.l < 0.5 {
        vec![shadow(1., 4., 0.28), shadow(3., 10., 0.16)]
    } else {
        vec![shadow(1., 3., 0.05), shadow(3., 10., 0.04)]
    };
    element.bg(raised_fill(colors, false)).shadow(shadows)
}

pub fn raised_fill(colors: Theme, hovered: bool) -> Background {
    gradient(match (colors.background.l < 0.5, hovered) {
        (false, false) => (0xffffff, 0xfcf4e2),
        (false, true) => (0xfffdf7, 0xfaefd6),
        (true, false) => (0x46413b, 0x3a332a),
        (true, true) => (0x4e4840, 0x433a2f),
    })
}

fn gradient((top, bottom): (u32, u32)) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(rgb(top), 0.),
        linear_color_stop(rgb(bottom), 1.),
    )
}

pub(super) struct Relief {
    pub(super) rest: Background,
    pub(super) hover: Background,
    pub(super) pressed: Background,
    pub(super) raised: Vec<BoxShadow>,
    pub(super) sunk: Vec<BoxShadow>,
}

pub(super) fn relief(primary: bool, colors: &Theme) -> Relief {
    let dark = colors.background.l < 0.5;
    let (rest, hover, pressed, lit, rim, cast) = match (primary, dark) {
        (false, false) => (
            (0xfdfcfb, 0xf1efec),
            (0xffffff, 0xf6f4f2),
            (0xe8e5e1, 0xf1efec),
            1.,
            0.1,
            0.14,
        ),
        (false, true) => (
            (0x3f3a36, 0x2d2926),
            (0x48423e, 0x35302d),
            (0x221f1c, 0x2b2724),
            0.22,
            0.35,
            0.5,
        ),
        (true, false) => (
            (0x46403b, 0x1f1b18),
            (0x504a44, 0x29241f),
            (0x141110, 0x231f1b),
            0.28,
            0.6,
            0.35,
        ),
        (true, true) => (
            (0xffffff, 0xe6e2dc),
            (0xffffff, 0xf0ece7),
            (0xcfcac3, 0xdedad4),
            1.,
            0.22,
            0.6,
        ),
    };
    let shadow = |y: f32, blur: f32, alpha: f32| {
        BoxShadow::new(px(0.), px(y), gpui::black().opacity(alpha)).blur_radius(px(blur))
    };
    Relief {
        rest: gradient(rest),
        hover: gradient(hover),
        pressed: gradient(pressed),
        raised: vec![
            BoxShadow::new(px(0.), px(1.), gpui::white().opacity(lit)).inset(),
            shadow(-2., 0., rim).inset(),
            shadow(1., 1., cast),
            shadow(2., 4., cast * 0.6),
        ],
        sunk: vec![shadow(1., 3., rim).inset()],
    }
}
