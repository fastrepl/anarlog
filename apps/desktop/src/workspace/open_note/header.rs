use gpui::{
    AnyElement, App, Context, FontWeight, MouseButton, SharedString, Window, div, prelude::*, px,
};

use super::{MenuAction, NoteEvent, NoteView, Route, Theme, folder_label, icon};
use crate::{
    i18n,
    ui::{
        a11y::Accessible,
        theme::{system_font, theme},
    },
    workspace::facehash,
};

impl NoteView {
    pub(super) fn note_header(
        &self,
        summary: bool,
        cx: &Context<Self>,
    ) -> impl Fn(AnyElement, &mut Window, &mut App) -> AnyElement + use<> {
        let note = cx.weak_entity();
        move |block, window, cx| {
            note.update(cx, |this, cx| {
                let colors = theme(window);
                let header = this.body_header(!summary, colors, cx);
                if summary {
                    div().child(block).child(header)
                } else {
                    div()
                        .child(header)
                        .child(block)
                        .children(this.memo_templates_overlay(colors, cx))
                }
                .into_any_element()
            })
            .unwrap_or_else(|_| div().into_any_element())
        }
    }

    pub(super) fn body_header(
        &self,
        show_title: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let folder = folder_label(&self.details.folder_path);
        let metadata = &self.details.metadata;
        let date = metadata.date(self.clock, cx);
        let people = &metadata.people;
        let event = metadata.event.as_ref().map(|title| {
            if title.is_empty() {
                i18n::t_shared("Untitled", cx)
            } else {
                title.clone()
            }
        });
        let info = |id: &'static str, label: SharedString| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .a11y_button(label)
                .flex()
                .min_w_0()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .hover(|s| s.underline())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_menu(window, cx);
                    this.open_submenu(MenuAction::MeetingInfo, window, cx);
                }))
        };
        let calendar = |name: SharedString| {
            info("note-calendar", name.clone())
                .max_w_full()
                .text_color(colors.foreground)
                .child(icon("editor/Calendar04Icon.svg", 14., colors.foreground))
                .child(div().truncate().child(name))
        };
        let row =
            div()
                .debug_selector(|| "note-metadata".into())
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_1()
                .text_size(px(13.))
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .when_some(
                    event.clone().or_else(|| date.clone().map(Into::into)),
                    |row, name| row.child(calendar(name)),
                )
                .when(!people.is_empty(), |row| {
                    let person = |index: usize| {
                        people.get(index).map(|(human, name)| {
                            let human = human.clone();
                            let name: SharedString = name.clone().into();
                            div()
                                .id(("note-person", index))
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_color(colors.foreground)
                                .when(!human.is_empty(), |v| {
                                    v.a11y_link(name.clone())
                                        .cursor_pointer()
                                        .hover(|s| s.underline())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(NoteEvent::Open(Route::Human(human.clone())))
                                        }))
                                        .child(facehash(&name, 14.))
                                })
                                .child(div().min_w_0().truncate().child(name))
                                .into_any_element()
                        })
                    };
                    let msgid = match people.len() {
                        1 => "with <0>{name}</0>",
                        2 => "with <0>{name}</0>, <1>{other}</1>",
                        _ => "with <0>{name}</0>, <1>{other}</1> <2>and {count} more</2>",
                    };
                    let count = people.len().saturating_sub(2).to_string();
                    let phrase = i18n::tf(msgid, &[("count", &count)], cx);
                    let segments = i18n::rich_segments(&phrase);
                    row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .max_w_full()
                            .when(event.is_none(), |v| v.child("·"))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .min_w_0()
                                    .max_w_full()
                                    .children(segments.into_iter().filter_map(|segment| {
                                        match segment {
                                            i18n::RichSegment::Text(text) => Some(
                                                div()
                                                    .whitespace_nowrap()
                                                    .child(text)
                                                    .into_any_element(),
                                            ),
                                            i18n::RichSegment::Tagged { index: 2, text } => {
                                                let more: SharedString = text.into();
                                                let names = people[2.min(people.len())..]
                                                    .iter()
                                                    .map(|(_, name)| name.as_ref())
                                                    .collect::<Vec<_>>()
                                                    .join(", ");
                                                Some(
                                                    info("note-more-people", more.clone())
                                                        .tooltip(crate::ui::components::tooltip(
                                                            names,
                                                        ))
                                                        .child(more)
                                                        .into_any_element(),
                                                )
                                            }
                                            i18n::RichSegment::Tagged {
                                                index: index @ (0 | 1),
                                                ..
                                            } => person(index),
                                            i18n::RichSegment::Tagged { .. } => None,
                                        }
                                    })),
                            ),
                    )
                })
                .when_some(date.filter(|_| event.is_some()), |row, time| {
                    let label: SharedString = i18n::tf("at {time}", &[("time", &time)], cx).into();
                    row.child(info("note-time", label.clone()).child(label))
                })
                .when(!folder.is_empty() && self.tabs().len() == 1, |row| {
                    row.child("·").child(
                        div()
                            .id("note-breadcrumb-folder")
                            .debug_selector(|| "note-breadcrumb-folder".into())
                            .a11y_link(folder.clone())
                            .max_w(px(144.))
                            .truncate()
                            .hover(|view| view.text_color(colors.foreground))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.emit(NoteEvent::Open(this.folder_route()))
                            }))
                            .child(folder),
                    )
                })
                .when_some(self.home_chip(colors, cx), |row, chip| {
                    row.child("·").child(chip)
                });
        div()
            .debug_selector(|| "note-body-header".into())
            .font_family(system_font(cx))
            .px(px(12.))
            .pb(px(16.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(show_title, |v| {
                v.child(
                    div()
                        .debug_selector(|| "note-body-title".into())
                        .pt(px(4.))
                        .pb(px(3.))
                        .text_size(px(28.))
                        .line_height(px(35.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(colors.foreground)
                        .when_else(
                            self.has_unsaved_summary(cx),
                            |v| v.child(self.title.read(cx).buffer.text.clone()),
                            |v| v.child(self.title.clone()),
                        ),
                )
            })
            .child(row)
    }
}
