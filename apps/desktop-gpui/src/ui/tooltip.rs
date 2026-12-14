//! A hover hint: one line of text in a small popover, shown by GPUI's `tooltip`.

use gpui::{
    AnyView, App, AppContext, Context, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, div,
};

use super::theme::{Theme, radius, theme};

pub struct Tooltip {
    label: SharedString,
    colors: Theme,
}

impl Tooltip {
    /// The builder `.tooltip(...)` takes for a hint reading `label`.
    pub fn text(label: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
        let label = label.into();
        move |window, cx| {
            let colors = theme(window);
            let label = label.clone();
            cx.new(move |_| Tooltip { label, colors }).into()
        }
    }
}

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(radius::MD)
            .border_1()
            .border_color(self.colors.border)
            .bg(self.colors.popover)
            .text_xs()
            .text_color(self.colors.popover_foreground)
            .shadow_md()
            .child(self.label.clone())
    }
}
