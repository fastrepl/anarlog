use gpui::{
    AnyElement, App, Background, Div, ElementId, InteractiveElement, Interactivity, IntoElement,
    ParentElement, RenderOnce, SharedString, Stateful, StatefulInteractiveElement, StyleRefinement,
    Styled, Window, div, prelude::*, px,
};

use crate::ui::{
    a11y::Accessible,
    components::{raised, raised_fill},
    theme::{MEDIUM, Theme, radius},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Outline,
    Raised,
    Ghost,
}

#[derive(IntoElement)]
pub struct Button {
    base: Stateful<Div>,
    hover: Background,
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
        let (base, hover) = match variant {
            ButtonVariant::Primary => (
                base.bg(colors.primary)
                    .text_color(colors.primary_foreground),
                colors.primary.opacity(0.8).into(),
            ),
            ButtonVariant::Outline => (
                base.border_1()
                    .border_color(colors.input)
                    .bg(colors.background),
                colors.accent.into(),
            ),
            ButtonVariant::Raised => (
                raised(base.border_1().border_color(colors.border), *colors),
                raised_fill(*colors, true),
            ),
            ButtonVariant::Ghost => (base, colors.accent.into()),
        };
        Self {
            base,
            hover,
            disabled: false,
        }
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
        let hover = self.hover;
        self.base.when_else(
            self.disabled,
            |button| button.opacity(0.5),
            |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .active(|style| style.top(px(1.)))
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
