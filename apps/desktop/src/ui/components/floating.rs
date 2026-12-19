use gpui::{Div, Pixels, div, prelude::*, px};

use crate::ui::theme::{Theme, radius};

pub const BORDER: Pixels = px(1.);
const RING_PADDING: Pixels = px(2.);
pub const MENU_PADDING: Pixels = px(6.);

pub fn ring(colors: Theme) -> Div {
    div()
        .p(RING_PADDING)
        .rounded(radius::FLOATING)
        .border_1()
        .border_color(colors.app_floating_border)
        .bg(colors.app_floating_chrome)
        .text_color(colors.popover_foreground)
        .shadow_lg()
}

pub fn panel_radius() -> Pixels {
    radius::nested(radius::FLOATING, BORDER + RING_PADDING)
}

pub fn panel(colors: Theme) -> Div {
    div()
        .rounded(panel_radius())
        .border_1()
        .border_color(colors.app_floating_border)
        .bg(colors.app_floating_panel)
}

pub fn menu(colors: Theme) -> Div {
    panel(colors).p(MENU_PADDING).flex().flex_col()
}

pub fn inner_radius(padding: Pixels) -> Pixels {
    radius::nested(panel_radius(), BORDER + padding)
}
