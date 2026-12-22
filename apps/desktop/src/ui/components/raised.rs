use gpui::{
    Background, BoxShadow, Hsla, Styled, linear_color_stop, linear_gradient, point, px, rgb,
};

use crate::ui::theme::Theme;

pub fn raised<E: Styled>(element: E, colors: Theme) -> E {
    let dark = colors.background.l < 0.5;
    let edge = Hsla::from(rgb(if dark { 0x78350f } else { 0xd97706 }));
    let shadow = |y: f32, blur: f32, color: Hsla, inset: bool| BoxShadow {
        color,
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset,
    };
    let shadows = if dark {
        vec![
            shadow(1., 0., gpui::white().opacity(0.07), true),
            shadow(-1., 0., edge.opacity(0.25), true),
            shadow(1., 2., gpui::black().opacity(0.35), false),
        ]
    } else {
        vec![
            shadow(1., 0., gpui::white(), true),
            shadow(-1., 0., edge.opacity(0.12), true),
            shadow(1., 2., edge.opacity(0.12), false),
            shadow(2., 6., gpui::black().opacity(0.04), false),
        ]
    };
    element.bg(raised_fill(colors, false)).shadow(shadows)
}

pub fn raised_fill(colors: Theme, hovered: bool) -> Background {
    let (top, bottom) = match (colors.background.l < 0.5, hovered) {
        (false, false) => (0xffffff, 0xfdf8ec),
        (false, true) => (0xfffdf7, 0xfbf1da),
        (true, false) => (0x46413b, 0x3a332a),
        (true, true) => (0x4e4840, 0x433a2f),
    };
    linear_gradient(
        180.,
        linear_color_stop(rgb(top), 0.),
        linear_color_stop(rgb(bottom), 1.),
    )
}
