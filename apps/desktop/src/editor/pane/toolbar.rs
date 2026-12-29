use gpui::{
    AnyElement, AvailableSpace, Bounds, Global, Size, Stateful, deferred, point, size, svg,
};

use super::*;
use crate::{
    editor::transform::selected_blocks,
    ui::{
        components::tooltip,
        theme::{Theme, radius},
    },
};

const GAP: Pixels = px(8.);
const MARGIN: Pixels = px(8.);
const BUTTON: Pixels = px(28.);
const LINK_FIELD: Pixels = px(224.);

const MARKS: [(&str, &str, &str); 2] = [
    ("bold", "editor/TextBoldIcon.svg", "Bold"),
    ("italic", "editor/TextItalicIcon.svg", "Italic"),
];
const FOLDED_MARKS: [(&str, &str, &str); 4] = [
    (
        "strike",
        "editor/TextStrikethroughIcon.svg",
        "Strikethrough",
    ),
    ("underline", "editor/TextUnderlineIcon.svg", "Underline"),
    ("highlight", "editor/HighlighterIcon.svg", "Highlight"),
    ("code", "editor/CodeIcon.svg", "Code"),
];

struct AllMarksShown;

impl Global for AllMarksShown {}

#[derive(Default)]
pub(super) struct FormatToolbar {
    anchor: Option<Bounds<Pixels>>,
    hold: Option<Hold>,
    just_refolded: bool,
}

struct Hold {
    selection: Range<usize>,
    anchor: Bounds<Pixels>,
    block: (u64, Point<Pixels>),
    marks: Vec<&'static str>,
}

impl EditorPane {
    pub(super) fn format_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let selection = self.model.as_ref().map(|model| model.selection.range());
        let linking = self.link_field_has_its_text();
        if self.link_input.is_some() && !linking {
            cx.defer_in(window, |this, window, cx| {
                if !this.link_field_has_its_text() {
                    this.close_link_editor(window, cx);
                }
            });
        }
        self.toolbar
            .hold
            .take_if(|hold| linking || Some(&hold.selection) != selection.as_ref());
        let bar = if linking {
            self.link_bar(window, cx)
        } else {
            self.format_bar(window, cx)
        };
        if bar.is_none() {
            self.toolbar = FormatToolbar::default();
        }
        let mut bar = bar?;
        let entity = cx.entity();
        Some(deferred(
            canvas(
                move |viewport, window, cx| {
                    let (anchor, inset) = entity.update(cx, |this, _| {
                        (this.toolbar_anchor(viewport, linking), this.bottom_inset)
                    });
                    let anchor = anchor?;
                    let width = (viewport.size.width - MARGIN * 2.).max(px(0.));
                    let bar_size = bar.layout_as_root(
                        size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
                        window,
                        cx,
                    );
                    bar.prepaint_at(
                        toolbar_origin(anchor, viewport, inset, bar_size),
                        window,
                        cx,
                    );
                    Some(bar)
                },
                |_, bar: Option<AnyElement>, window, cx| {
                    if let Some(mut bar) = bar {
                        bar.paint(window, cx);
                    }
                },
            )
            .absolute()
            .inset_0(),
        ))
    }

    pub(super) fn ignore_repeat_of_refold(
        &mut self,
        event: &gpui::MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        if event.click_count == 1 {
            self.toolbar.just_refolded = false;
        } else if self.toolbar.just_refolded {
            cx.stop_propagation();
        }
    }

    fn format_bar(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let model = self.model.as_ref()?;
        if model.selection.is_empty()
            || model.composing()
            || self.dragging
            || self.spell_menu.is_some()
        {
            return None;
        }
        let can_format = !self.read_only
            && !crate::ui::a11y::is_window_input_blocked(window, cx)
            && takes_marks(model);
        let can_comment = self.can_comment && self.capture_selection_comment_anchor().is_some();
        if !can_format && !can_comment {
            return None;
        }
        let colors = theme(window);
        let linked = model.mark_active("link");
        let expanded = cx.has_global::<AllMarksShown>();
        let folded = self.shown_folded_marks(expanded);
        let (more_id, more_icon, more_label) = if expanded {
            (
                "fewer-formatting",
                "workspace/ArrowLeft01Icon.svg",
                "Show less",
            )
        } else {
            (
                "more-formatting",
                "editor/MoreHorizontalIcon.svg",
                "Show more",
            )
        };
        Some(
            bar_frame("format-toolbar", colors)
                .a11y_group(gpui::Role::Toolbar, "Format selection")
                .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.hold_toolbar(cx)))
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    if *hovered {
                        this.hold_toolbar(cx);
                    } else if this.toolbar.hold.take().is_some() {
                        cx.notify();
                    }
                }))
                .when(can_format, |bar| {
                    bar.child(
                        div()
                            .id("format-marks")
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .min_w_0()
                            .overflow_x_scroll()
                            .children(MARKS.map(|mark| self.mark_button(mark, colors, cx)))
                            .child(
                                bar_button(
                                    "link",
                                    "sharing/LinkIcon.svg",
                                    "Link",
                                    linked,
                                    colors,
                                    cx,
                                    |this, window, cx| this.open_link_editor(window, cx),
                                )
                                .aria_toggled(crate::ui::a11y::toggled(linked)),
                            )
                            .children(
                                folded
                                    .into_iter()
                                    .map(|mark| self.mark_button(mark, colors, cx)),
                            )
                            .child(
                                bar_button(
                                    more_id,
                                    more_icon,
                                    more_label,
                                    false,
                                    colors,
                                    cx,
                                    move |this, _, cx| {
                                        if expanded {
                                            cx.remove_global::<AllMarksShown>();
                                        } else {
                                            cx.set_global(AllMarksShown);
                                        }
                                        this.toolbar.just_refolded = true;
                                        if let (Some(hold), Some(model)) =
                                            (&mut this.toolbar.hold, &this.model)
                                        {
                                            hold.marks.retain(|kind| model.mark_active(kind));
                                        }
                                        cx.refresh_windows();
                                    },
                                )
                                .aria_expanded(expanded),
                            ),
                    )
                })
                .when(can_comment && can_format, |bar| {
                    bar.child(
                        div()
                            .mx(px(2.))
                            .w(px(1.))
                            .h(px(20.))
                            .flex_shrink_0()
                            .bg(colors.border),
                    )
                })
                .when(can_comment, |bar| {
                    bar.child(
                        text_button("comment-selection", "Comment", colors, cx, |this, _, cx| {
                            this.request_comment_on_selection(cx);
                        })
                        .child(
                            svg()
                                .path("editor/QuotesIcon.svg")
                                .size(px(14.))
                                .text_color(colors.muted_foreground),
                        )
                        .child(crate::i18n::t("Comment", cx)),
                    )
                })
                .into_any_element(),
        )
    }

    fn link_bar(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let input = self.link_input.as_ref()?.input.clone();
        let colors = theme(window);
        let linked = self
            .model
            .as_ref()
            .is_some_and(|model| model.mark_active("link"));
        Some(
            bar_frame("link-editor", colors)
                .a11y_group(gpui::Role::Group, "Link")
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_link_editor(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(div().w(LINK_FIELD).min_w_0().child(input))
                .child(bar_button(
                    "save-link",
                    "editor/CheckIcon.svg",
                    "Save",
                    false,
                    colors,
                    cx,
                    |this, window, cx| this.commit_link(window, cx),
                ))
                .when(linked, |bar| {
                    bar.child(
                        text_button("remove-link", "Remove", colors, cx, |this, window, cx| {
                            this.remove_link(window, cx)
                        })
                        .child(crate::i18n::t("Remove", cx)),
                    )
                })
                .child(bar_button(
                    "cancel-link",
                    "editor/XIcon.svg",
                    "Cancel",
                    false,
                    colors,
                    cx,
                    |this, window, cx| this.close_link_editor(window, cx),
                ))
                .into_any_element(),
        )
    }

    fn mark_button(
        &self,
        (kind, icon, label): (&'static str, &'static str, &'static str),
        colors: Theme,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let on = self
            .model
            .as_ref()
            .is_some_and(|model| model.mark_active(kind));
        bar_button(kind, icon, label, on, colors, cx, move |this, _, cx| {
            if let Some(model) = &mut this.model {
                let before = model.revision;
                let result = model.toggle_mark(kind);
                this.edited(before, result, cx);
            }
        })
        .aria_toggled(crate::ui::a11y::toggled(on))
    }

    fn shown_folded_marks(
        &self,
        expanded: bool,
    ) -> Vec<(&'static str, &'static str, &'static str)> {
        let kept = self.toolbar.hold.as_ref().map(|hold| &hold.marks);
        FOLDED_MARKS
            .into_iter()
            .filter(|(kind, _, _)| {
                self.supports_mark(kind)
                    && (expanded
                        || kept.is_some_and(|marks| marks.contains(kind))
                        || self
                            .model
                            .as_ref()
                            .is_some_and(|model| model.mark_active(kind)))
            })
            .collect()
    }

    fn hold_toolbar(&mut self, cx: &Context<Self>) {
        if self.toolbar.hold.is_some() {
            return;
        }
        let (Some(anchor), Some(model)) = (self.toolbar.anchor, &self.model) else {
            return;
        };
        let selection = model.selection.range();
        let Some(block) = self
            .layouts
            .values()
            .filter(|layout| {
                let row = layout.block_start + layout.row.start;
                let row_end = layout.block_start + layout.row.position(layout.row.text.len());
                row < selection.end && selection.start < row_end
            })
            .min_by_key(|layout| layout.block_start + layout.row.start)
            .map(|layout| (layout.row.id, layout.layout.bounds().origin))
        else {
            return;
        };
        self.toolbar.hold = Some(Hold {
            anchor,
            block,
            marks: self
                .shown_folded_marks(cx.has_global::<AllMarksShown>())
                .into_iter()
                .map(|(kind, _, _)| kind)
                .collect(),
            selection,
        });
    }

    fn toolbar_anchor(
        &mut self,
        viewport: Bounds<Pixels>,
        linking: bool,
    ) -> Option<Bounds<Pixels>> {
        let held = self.toolbar.hold.as_ref().and_then(|hold| {
            let (id, origin) = hold.block;
            let moved = self.layouts.get(&id)?.layout.bounds().origin - origin;
            Some(hold.anchor + moved)
        });
        let anchor = held.or_else(|| {
            let selected = self.selection_bounds();
            self.toolbar.anchor = selected.or(self.toolbar.anchor.filter(|_| linking));
            self.toolbar.anchor
        });
        if linking {
            return Some(anchor.unwrap_or(Bounds::new(viewport.origin, Size::default())));
        }
        let visible = anchor
            .filter(|anchor| anchor.bottom() > viewport.top() && anchor.top() < viewport.bottom());
        if held.is_none() || visible.is_none() {
            self.toolbar.hold = None;
        }
        visible
    }

    fn selection_bounds(&self) -> Option<Bounds<Pixels>> {
        let selection = self.model.as_ref()?.selection;
        if selection.is_empty() {
            return self
                .layouts
                .values()
                .find_map(|layout| layout.caret_bounds(selection.head, self.wrap_end));
        }
        let range = selection.range();
        self.layouts
            .values()
            .flat_map(|layout| {
                let row = layout.block_start + layout.row.start;
                let row_end = layout.block_start + layout.row.position(layout.row.text.len());
                let (start, end) = (range.start.max(row), range.end.min(row_end));
                if start < end {
                    layout.line_rects(start, end)
                } else {
                    Vec::new()
                }
            })
            .chain(
                self.image_bounds
                    .values()
                    .filter(|(start, _)| range.contains(start))
                    .map(|(_, bounds)| *bounds),
            )
            .reduce(|all, bounds| all.union(&bounds))
    }
}

fn takes_marks(model: &EditorModel) -> bool {
    let range = model.selection.range();
    selected_blocks(&model.document, range.clone()).is_ok_and(|blocks| {
        blocks.iter().any(|block| {
            block.node.kind() != "codeBlock"
                && range.start.max(block.start)
                    < range.end.min(block.start + block.node.children.units())
        })
    })
}

fn toolbar_origin(
    selection: Bounds<Pixels>,
    viewport: Bounds<Pixels>,
    bottom_inset: Pixels,
    bar: Size<Pixels>,
) -> Point<Pixels> {
    let bottom = viewport.bottom() - bottom_inset;
    let room_above = selection.top() - viewport.top();
    let y = if room_above >= bar.height + GAP + MARGIN || room_above > bottom - selection.bottom() {
        selection.top() - GAP - bar.height
    } else {
        selection.bottom() + GAP
    };
    point(
        (selection.center().x - bar.width / 2.)
            .min(viewport.right() - MARGIN - bar.width)
            .max(viewport.left() + MARGIN),
        y.min(bottom - MARGIN - bar.height)
            .max(viewport.top() + MARGIN),
    )
}

pub(super) fn web_address(typed: &str) -> String {
    let secure = format!("https://{typed}");
    let host = typed.split(['/', '?', '#']).next().unwrap_or_default();
    let is_site = !host.is_empty()
        && !host.contains('@')
        && !typed.contains(|c: char| c.is_whitespace() || c == '\\')
        && url::Url::parse(&secure).is_ok_and(|url| {
            url.domain().is_some_and(|domain| {
                domain.contains('.') && domain.split('.').all(|label| !label.is_empty())
            })
        });
    if is_site { secure } else { typed.to_owned() }
}

fn bar_frame(id: &'static str, colors: Theme) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .max_w_full()
        .flex()
        .items_center()
        .gap(px(2.))
        .p_1()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.border)
        .bg(colors.popover)
        .shadow_lg()
        .cursor_default()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
}

fn bar_button(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    on: bool,
    colors: Theme,
    cx: &Context<EditorPane>,
    press: impl Fn(&mut EditorPane, &mut Window, &mut Context<EditorPane>) + Clone + 'static,
) -> Stateful<gpui::Div> {
    pressable(id, label, cx, press)
        .group(id)
        .size(BUTTON)
        .justify_center()
        .tooltip(tooltip(crate::i18n::t(label, cx)))
        .when_else(
            on,
            |view| view.bg(colors.primary),
            |view| view.hover(|style| style.bg(colors.accent)),
        )
        .child(
            svg()
                .path(icon)
                .size(px(16.))
                .text_color(if on {
                    colors.primary_foreground
                } else {
                    colors.muted_foreground
                })
                .when(!on, |svg| {
                    svg.group_hover(id, |style| style.text_color(colors.accent_foreground))
                }),
        )
}

fn text_button(
    id: &'static str,
    label: &'static str,
    colors: Theme,
    cx: &Context<EditorPane>,
    press: impl Fn(&mut EditorPane, &mut Window, &mut Context<EditorPane>) + Clone + 'static,
) -> Stateful<gpui::Div> {
    pressable(id, label, cx, press)
        .h(BUTTON)
        .px(px(10.))
        .gap(px(4.))
        .text_xs()
        .text_color(colors.popover_foreground)
        .hover(|style| style.bg(colors.accent))
}

fn pressable(
    id: &'static str,
    label: &'static str,
    cx: &Context<EditorPane>,
    press: impl Fn(&mut EditorPane, &mut Window, &mut Context<EditorPane>) + Clone + 'static,
) -> Stateful<gpui::Div> {
    let click = press.clone();
    div()
        .id(id)
        .a11y_button(crate::i18n::t(label, cx))
        .a11y_press(cx, press)
        .flex()
        .flex_shrink_0()
        .items_center()
        .rounded(radius::FULL)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                click(this, window, cx);
                cx.stop_propagation();
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::web_address;

    #[test]
    fn a_typed_link_gets_https_only_when_it_names_a_site() {
        for site in ["example.com", "example.com:8080/a?b=c.d", "예시.example/x"] {
            assert_eq!(web_address(site), format!("https://{site}"));
        }
        for other in [
            "",
            "notes",
            ".",
            "../secret",
            "foo.",
            "see example.com",
            "a\\b.com",
            "me@example.com",
            "@example.com",
            "/notes.md",
            "//example.com",
            "mailto:me@example.com",
            "javascript:alert(1.5)",
            "http://example.com",
            "https://example.com",
        ] {
            assert_eq!(web_address(other), other);
        }
    }
}
