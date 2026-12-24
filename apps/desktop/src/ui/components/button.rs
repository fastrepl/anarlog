use gpui::{
    AnyElement, App, Background, BoxShadow, Div, ElementId, Hsla, InteractiveElement,
    Interactivity, IntoElement, ParentElement, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement, StyleRefinement, Styled, Window, div, prelude::*, px,
};

use crate::ui::{
    a11y::Accessible,
    components::raised::relief,
    theme::{MEDIUM, Theme, radius},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Outline,
    Ghost,
}

#[derive(IntoElement)]
pub struct Button {
    base: Stateful<Div>,
    variant: ButtonVariant,
    hover: Background,
    sunk: Option<(Background, Vec<BoxShadow>)>,
    disabled: bool,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, variant: ButtonVariant, colors: &Theme) -> Self {
        let base = div()
            .id(id)
            .h(px(28.))
            .px(px(10.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_1()
            .rounded(radius::FULL)
            .text_xs()
            .line_height(px(16.))
            .font_weight(MEDIUM)
            .whitespace_nowrap()
            .relative();
        let (base, hover): (_, Hsla) = match variant {
            ButtonVariant::Primary => (
                base.bg(colors.primary)
                    .text_color(colors.primary_foreground),
                colors.primary.opacity(0.8),
            ),
            ButtonVariant::Outline => (
                base.border_1()
                    .border_color(colors.input)
                    .bg(colors.background),
                colors.accent,
            ),
            ButtonVariant::Ghost => (base, colors.accent),
        };
        Self {
            base,
            variant,
            hover: hover.into(),
            sunk: None,
            disabled: false,
        }
    }

    pub fn raised(mut self, colors: &Theme) -> Self {
        let relief = relief(self.variant == ButtonVariant::Primary, colors);
        self.base = self.base.bg(relief.rest).shadow(relief.raised);
        self.hover = relief.hover;
        self.sunk = Some((relief.pressed, relief.sunk));
        self
    }

    pub fn large(mut self) -> Self {
        self.base = self
            .base
            .h(px(36.))
            .gap(px(6.))
            .text_sm()
            .line_height(px(20.));
        self
    }

    pub fn label(self, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        self.a11y_button(label.clone()).child(label)
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self { hover, sunk, .. } = self;
        self.base.when_else(
            self.disabled,
            |button| button.opacity(0.5),
            |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .active(move |style| match sunk {
                        Some((pressed, sunk)) => style.pt(px(2.)).bg(pressed).shadow(sunk),
                        None => style.top(px(1.)),
                    })
            },
        )
    }
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl ParentElement for Button {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(elements)
    }
}

impl InteractiveElement for Button {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl StatefulInteractiveElement for Button {}
