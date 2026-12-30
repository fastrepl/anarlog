use gpui::{
    AnyElement, App, BoxShadow, Div, ElementId, Hsla, InteractiveElement, Interactivity,
    IntoElement, ParentElement, Pixels, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement, StyleRefinement, Styled, Window, div, prelude::*, px, svg,
};

use crate::ui::{
    a11y::Accessible,
    components::{raised, raised_fill},
    theme::{MEDIUM, Theme, radius},
};

pub const BUTTON_HEIGHT: Pixels = px(32.);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Outline,
    Raised,
    Ghost,
    Muted,
    Link,
    Destructive,
    OutlineDestructive,
    GhostDestructive,
}

#[derive(IntoElement)]
pub struct Button {
    base: Stateful<Div>,
    variant: ButtonVariant,
    foreground: Hsla,
    colors: Theme,
    disabled: bool,
    focus_ring: bool,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, variant: ButtonVariant, colors: &Theme) -> Self {
        let base = div()
            .id(id)
            .h(BUTTON_HEIGHT)
            .px_3()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .rounded(radius::FULL)
            .text_xs()
            .line_height(px(16.))
            .font_weight(MEDIUM)
            .whitespace_nowrap()
            .relative();
        let (background, foreground) = match variant {
            ButtonVariant::Primary => (Some(colors.primary), colors.primary_foreground),
            ButtonVariant::Secondary => (Some(colors.secondary), colors.secondary_foreground),
            ButtonVariant::Outline | ButtonVariant::OutlineDestructive => {
                (Some(colors.background), colors.foreground)
            }
            ButtonVariant::Raised | ButtonVariant::Ghost => (None, colors.foreground),
            ButtonVariant::Muted => (None, colors.muted_foreground),
            ButtonVariant::Link => (None, colors.primary),
            ButtonVariant::Destructive => (Some(colors.destructive), colors.destructive_foreground),
            ButtonVariant::GhostDestructive => (None, colors.alert_foreground),
        };
        let outlined = matches!(
            variant,
            ButtonVariant::Outline | ButtonVariant::OutlineDestructive
        );
        Self {
            base: base
                .text_color(foreground)
                .when_some(background, |button, background| button.bg(background))
                .when(outlined, |button| {
                    button.border_1().border_color(colors.input)
                })
                .when(variant == ButtonVariant::Raised, |button| {
                    raised(button.border_1().border_color(colors.border), *colors)
                }),
            variant,
            foreground,
            colors: *colors,
            disabled: false,
            focus_ring: false,
        }
    }

    pub fn large(mut self) -> Self {
        self.base = self.base.h(px(36.)).text_sm().line_height(px(20.));
        self
    }

    pub fn icon(self, path: impl Into<SharedString>, size: f32) -> Self {
        let color = self.foreground;
        self.child(
            svg()
                .path(path)
                .size(px(size))
                .flex_shrink_0()
                .text_color(color),
        )
    }

    pub fn label(self, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        self.a11y_button(label.clone()).child(label)
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn focus_ring(mut self) -> Self {
        self.focus_ring = true;
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let (variant, colors) = (self.variant, self.colors);
        let highlight = move |style: StyleRefinement| match variant {
            ButtonVariant::Primary => style.bg(colors.primary.opacity(0.8)),
            ButtonVariant::Secondary => style.bg(colors.secondary.opacity(0.8)),
            ButtonVariant::Outline | ButtonVariant::Ghost => style.bg(colors.accent),
            ButtonVariant::Raised => style.bg(raised_fill(colors, true)),
            ButtonVariant::Muted => style.bg(colors.accent).text_color(colors.accent_foreground),
            ButtonVariant::Link => style.underline(),
            ButtonVariant::Destructive => style.bg(colors.destructive.opacity(0.8)),
            ButtonVariant::OutlineDestructive => style
                .bg(colors.destructive.opacity(0.1))
                .border_color(colors.destructive)
                .text_color(colors.alert_foreground),
            ButtonVariant::GhostDestructive => style.bg(colors.destructive.opacity(0.1)),
        };
        let focused = move |style: StyleRefinement| {
            let style = highlight(style);
            if self.focus_ring {
                style.border_color(colors.ring).shadow(vec![
                    BoxShadow::new(px(0.), px(0.), colors.ring)
                        .spread_radius(px(1.))
                        .inset(),
                ])
            } else {
                style
            }
        };
        self.base.when_else(
            self.disabled,
            |button| button.opacity(0.5),
            |button| {
                button
                    .cursor_pointer()
                    .hover(highlight)
                    .focus_visible(focused)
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
