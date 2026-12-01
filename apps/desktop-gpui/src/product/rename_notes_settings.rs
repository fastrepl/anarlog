//! The "Rename notes with AI" row on the Meetings page (`workspace::rename_notes` runs the job).

use gpui::{AnyElement, Context, SharedString, Window, div, prelude::*};

use super::{
    controls::{self, setting_row},
    preferences_view::{PreferencesView, SelectOption},
};
use crate::i18n;
use crate::ui::{a11y::Accessible, theme::theme};
use crate::workspace::rename_notes::{self, Scope};

impl PreferencesView {
    pub(super) fn rename_notes_row(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let job = rename_notes::model(cx);
        let (scope, only_untitled, running, line, last_error) = {
            let state = job.read(cx);
            (
                state.scope,
                state.only_untitled,
                state.status.running(),
                state.status.line(cx),
                state
                    .last_error
                    .clone()
                    .filter(|_| matches!(state.status, rename_notes::Status::Done { .. })),
            )
        };
        let options = Scope::OPTIONS
            .iter()
            .map(|(_, value, label)| SelectOption::localized(*value, i18n::t_resolved(label, cx)))
            .collect();
        let scope_job = job.clone();
        let select = self.dropdown_select(
            "rename_notes_scope",
            options,
            scope.value(),
            i18n::t_resolved("Last 25 notes", cx),
            !running,
            false,
            controls::CONTROL_WIDTH,
            move |_, value, cx| {
                scope_job.update(cx, |job, cx| job.set_scope(&value, cx));
            },
            window,
            cx,
        );
        let only_untitled_title = i18n::t_resolved("Only untitled notes", cx);
        let toggle_job = job.clone();
        let toggle = controls::switch(
            "switch-rename_notes_only_untitled",
            only_untitled,
            !running,
            &colors,
            move |_, _, cx| {
                toggle_job.update(cx, |job, cx| job.set_only_untitled(!only_untitled, cx));
            },
        )
        .aria_label(only_untitled_title.text);
        let action_job = job.clone();
        let runtime = self.runtime.clone();
        let button = controls::outline_button(
            "rename-notes-action",
            if running {
                i18n::t("Cancel", cx)
            } else {
                i18n::t("Rename", cx)
            },
            true,
            &colors,
            Some(Box::new(move |_, _, cx| {
                action_job.update(cx, |job, cx| {
                    if job.status.running() {
                        job.cancel(cx);
                    } else {
                        job.start(runtime.clone(), cx);
                    }
                });
            })),
        );
        let warning = i18n::t(
            "Titles you typed will be replaced. Calendar titles are kept.",
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(setting_row(
                i18n::t_resolved("Rename notes with AI", cx).text,
                Some(
                    i18n::t(
                        "Give existing notes a title written from their summary, memo or transcript.",
                        cx,
                    )
                    .into(),
                ),
                true,
                select,
                &colors,
            ))
            .child(
                controls::nested(&colors)
                    .child(setting_row(
                        only_untitled_title.text,
                        Some(
                            i18n::t(
                                "Notes without a title or named after the meeting app and time.",
                                cx,
                            )
                            .into(),
                        ),
                        false,
                        toggle,
                        &colors,
                    ))
                    .when(!only_untitled, |view| {
                        view.child(
                            div()
                                .id("rename-notes-warning")
                                .a11y_text(warning)
                                .text_xs()
                                .text_color(colors.destructive)
                                .child(warning),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .when_some(line.map(SharedString::from), |view, status| {
                                        view.child(
                                            div()
                                                .id("rename-notes-status")
                                                .a11y_text(status.clone())
                                                .text_sm()
                                                .child(status),
                                        )
                                    })
                                    .when_some(last_error, |view, error| {
                                        view.child(controls::description(
                                            i18n::tf(
                                                "Last error: {error}",
                                                &[("error", &error)],
                                                cx,
                                            ),
                                            &colors,
                                        ))
                                    }),
                            )
                            .child(button),
                    ),
            )
            .into_any_element()
    }
}
