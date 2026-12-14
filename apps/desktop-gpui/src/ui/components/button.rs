//! Shipping's shadcn `Button`: a primary fill, an outline or a ghost, at `size="sm"` unless
//! [`Button::large`] picks the default size.

use gpui::{
    AnyElement, App, Div, ElementId, Hsla, InteractiveElement, Interactivity, IntoElement,
    ParentElement, RenderOnce, SharedString, Stateful, StatefulInteractiveElement, StyleRefinement,
    Styled, Window, div, prelude::*, px,
};

use crate::ui::{
    a11y::Accessible,
    theme::{MEDIUM, Theme, radius},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Outline,
    Ghost,
}

/// The variant's colors are set when the button is made, so the caller's own styles override them.
#[derive(IntoElement)]
pub struct Button {
    base: Stateful<Div>,
    hover: Hsla,
    disabled: bool,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, variant: ButtonVariant, colors: &Theme) -> Self {
        let base = div()
            .id(id)
            .h(px(28.))
            .px_3()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_2()
            .rounded(radius::FULL)
            .text_xs()
            .line_height(px(16.))
            .font_weight(MEDIUM)
            .whitespace_nowrap();
        let (base, hover) = match variant {
            ButtonVariant::Primary => (
                base.bg(colors.primary)
                    .text_color(colors.primary_foreground)
                    .shadow_xs(),
                colors.primary.opacity(0.9),
            ),
            ButtonVariant::Outline => (
                base.border_1()
                    .border_color(colors.input)
                    .bg(colors.background)
                    .shadow_xs(),
                colors.accent,
            ),
            ButtonVariant::Ghost => (base, colors.accent),
        };
        Self {
            base,
            hover,
            disabled: false,
        }
    }

    pub fn large(mut self) -> Self {
        self.base = self.base.h(px(36.)).px_4().text_sm().line_height(px(20.));
        self
    }

    /// The button's text, also its accessible name.
    pub fn label(self, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        self.a11y_button(label.clone()).child(label)
    }

    /// Dims the button and drops its hover and pointer. It doesn't block clicks.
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
            |button| button.cursor_pointer().hover(move |style| style.bg(hover)),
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
