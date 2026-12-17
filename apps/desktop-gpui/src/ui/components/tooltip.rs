use gpui::{
    AnyView, App, AppContext, Context, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, div,
};

use crate::ui::theme::{radius, theme};

pub fn tooltip(label: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let label = label.into();
    move |_, cx| cx.new(|_| Tooltip(label.clone())).into()
}

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        div()
            .px_2()
            .py_1()
            .rounded(radius::FULL)
            .border_1()
            .border_color(colors.border)
            .bg(colors.popover)
            .text_xs()
            .text_color(colors.popover_foreground)
            .shadow_md()
            .child(self.0.clone())
    }
}
