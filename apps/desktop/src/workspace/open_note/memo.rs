use std::sync::LazyLock;

use desktop_runtime::SessionId;
use gpui::{AnyElement, Context, Entity, SharedString, div, prelude::*, px};
use regex::Regex;
use serde_json::json;

use super::NoteView;
use crate::ui::a11y::Accessible;
use crate::{
    editor::EditorPane,
    meeting::{live::SessionMode, model::failure},
    ui::theme::{Theme, radius},
    workspace::templates::{Library, Template},
};

const DEFAULT_SUGGESTIONS: [&str; 3] = [
    "default-project-kickoff",
    "default-daily-standup",
    "default-one-on-one-meeting",
];

static CONTEXTUAL: LazyLock<[(&str, Regex); 4]> = LazyLock::new(|| {
    let rule = |pattern: &str| Regex::new(&format!("(?i){pattern}")).expect("template rule");
    [
        (
            "default-sales-discovery-call",
            rule(
                r"\b(sales|discovery|demo|prospect|lead|client|customer|pipeline|qualification|qualifying|pitch)\b",
            ),
        ),
        (
            "default-project-kickoff",
            rule(r"\b(kickoff|kick-off|project launch)\b"),
        ),
        (
            "default-daily-standup",
            rule(r"\b(standup|stand-up|daily sync|scrum)\b"),
        ),
        (
            "default-one-on-one-meeting",
            rule(r"\b(1:1|one[- ]on[- ]one)\b"),
        ),
    ]
});

fn has_sections(template: &Template) -> bool {
    template
        .sections
        .iter()
        .any(|section| !section.title.trim().is_empty())
}

pub(super) fn memo_templates(
    library: &Library,
    event_text: &str,
    participants: usize,
) -> Vec<Template> {
    let mut favorites: Vec<Template> = library
        .templates
        .iter()
        .filter(|template| template.pinned && has_sections(template))
        .cloned()
        .collect();
    favorites.sort_by(|a, b| {
        a.pin_order
            .unwrap_or(i64::MAX)
            .cmp(&b.pin_order.unwrap_or(i64::MAX))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    let available: Vec<&Template> = library
        .templates
        .iter()
        .filter(|template| {
            has_sections(template) && !favorites.iter().any(|favorite| favorite.id == template.id)
        })
        .collect();
    let mut preferred: Vec<&str> = CONTEXTUAL
        .iter()
        .filter(|(_, rule)| rule.is_match(event_text))
        .map(|(id, _)| *id)
        .collect();
    if participants == 2 {
        preferred.push("default-one-on-one-meeting");
    }
    preferred.extend(DEFAULT_SUGGESTIONS);
    let mut suggested: Vec<Template> = Vec::new();
    for id in preferred {
        if let Some(template) = available.iter().find(|template| template.id.as_ref() == id)
            && !suggested.iter().any(|chosen| chosen.id == template.id)
        {
            suggested.push((*template).clone());
        }
    }
    let mut fallback: Vec<&Template> = available
        .into_iter()
        .filter(|template| !suggested.iter().any(|chosen| chosen.id == template.id))
        .collect();
    fallback.sort_by_key(|template| template.title.to_lowercase());
    suggested.extend(fallback.into_iter().cloned());
    favorites.extend(suggested);
    favorites.truncate(DEFAULT_SUGGESTIONS.len());
    favorites
}

impl NoteView {
    pub(super) fn memo_editor(&self) -> Option<Entity<EditorPane>> {
        self.content.clone()?.downcast::<EditorPane>().ok()
    }

    pub(super) fn memo_templates_overlay(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let editor = self.memo_editor()?;
        if !editor.read(cx).is_pristine()
            || self.brief_generating()
            || self.mode == SessionMode::Active
            || self.tabs().contains(&super::NoteTab::Transcript)
        {
            return None;
        }
        let untitled = crate::i18n::t_shared("Untitled", cx);
        let rows = memo_templates(
            &self.templates,
            &self.details.event_text,
            self.details.participants,
        )
        .into_iter()
        .map(|template| {
            let title: SharedString = if template.title.is_empty() {
                untitled.clone()
            } else {
                template.title.to_string().into()
            };
            let selector = format!("memo-template-{}-title", template.id);
            let id = template.id.clone();
            div()
                .id(SharedString::from(format!("memo-template-{}", template.id)))
                .a11y_button(title.clone())
                .ml(px(-12.))
                .h_8()
                .max_w_full()
                .px_3()
                .rounded(radius::FULL)
                .flex()
                .items_center()
                .gap_2()
                .text_color(colors.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent).text_color(colors.foreground))
                .child(template.icon.render(16.))
                .child(
                    div()
                        .debug_selector(|| selector)
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(title),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(template) = this
                        .templates
                        .templates
                        .iter()
                        .find(|candidate| candidate.id == id)
                    {
                        let template = template.clone();
                        this.apply_memo_template(&template, cx);
                    }
                }))
        })
        .collect::<Vec<_>>();
        Some(
            div()
                .px(px(12.))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                .items_start()
                .children(self.brief_suggestion(colors, cx))
                .children(rows)
                .into_any_element(),
        )
    }

    fn apply_memo_template(&mut self, template: &Template, cx: &mut Context<Self>) {
        let Some(editor) = self.memo_editor() else {
            return;
        };
        let Some(session) = self
            .current
            .as_ref()
            .map(|session| session.summary.id.clone())
        else {
            return;
        };
        let titles: Vec<&str> = template
            .sections
            .iter()
            .map(|section| section.title.as_ref())
            .collect();
        editor.update(cx, |editor, cx| editor.apply_template(&titles, cx));
        self.memo_template = Some((session, template.id.clone()));
        crate::telemetry::track("template_applied", &[("entry_point", json!("memo"))]);
    }

    pub(super) fn memo_saved(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        let Some((pending, template)) = self.memo_template.take() else {
            return;
        };
        if &pending != session {
            return;
        }
        let session = session.clone();
        let reply = self.runtime.submit(move |services| async move {
            services
                .executor
                .execute(
                    "UPDATE session_documents SET template_id = ? WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL"
                        .into(),
                    vec![json!(template), json!(session)],
                )
                .await
                .map(|_| ())
                .map_err(failure)
        });
        cx.spawn(async move |this, cx| {
            if async { reply?.receive().await }.await.is_err() {
                let _ = this.update(cx, |this, cx| {
                    this.report(crate::i18n::tf_resolved(
                        "The template is in your note, but your summary may not use it. You can choose it again on the summary.",
                        &[],
                        cx,
                    ));
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{resource_list::Glyph, templates::Section};

    fn template(id: &str, title: &str, pinned: bool, sections: &[&str]) -> Template {
        Template {
            id: id.into(),
            title: title.into(),
            description: "".into(),
            pinned,
            pin_order: None,
            category: "".into(),
            icon: Glyph::template_default(),
            sections: sections
                .iter()
                .map(|title| Section {
                    title: (*title).into(),
                    description: "".into(),
                })
                .collect(),
            targets: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn ids(templates: &[Template]) -> Vec<&str> {
        templates
            .iter()
            .map(|template| template.id.as_ref())
            .collect()
    }

    #[gpui::test]
    fn template_rows_show_titles_that_fit_in_full(cx: &mut gpui::TestAppContext) {
        use crate::contracts::{EditorInit, LaneContext};

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("Intro".into()).unwrap().receive())
                .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let (note, cx) =
            cx.add_window_view(|window, cx| NoteView::new(runtime.clone(), window, cx));
        let session = open.summary.id.clone();
        note.update(cx, |note, cx| note.open(session.clone(), cx));
        let settle = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            for _ in 0..600 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.run_until_parked();
                if let Some(bounds) = cx.debug_bounds(selector) {
                    return bounds;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("{selector} never rendered");
        };
        while note.read_with(cx, |note, _| note.current.is_none()) {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let init = EditorInit {
            session_id: session.clone(),
            document: open.note.clone().unwrap(),
            return_focus: cx.update(|_, cx| cx.focus_handle()),
        };
        let memo = cx.update(|window, cx| {
            cx.new(|cx| {
                EditorPane::new(
                    LaneContext {
                        runtime: runtime.clone(),
                    },
                    init,
                    window,
                    cx,
                )
            })
        });
        note.update(cx, |note, cx| note.set_content(&session, memo.into(), cx));
        let shaped = |title: &str, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let run = gpui::TextRun {
                    len: title.len(),
                    font: gpui::Font {
                        weight: crate::ui::theme::MEDIUM,
                        ..gpui::font(crate::ui::theme::system_font(cx))
                    },
                    color: gpui::black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(title.to_owned().into(), px(14.), &[run], None)
                    .width
            })
        };
        for width in [900., 140., 700.] {
            cx.simulate_resize(gpui::size(px(width), px(600.)));
            for (selector, title) in [
                (
                    "memo-template-default-project-kickoff-title",
                    "Project Kickoff",
                ),
                ("memo-template-default-daily-standup-title", "Daily Standup"),
            ] {
                let bounds = settle(cx, selector);
                let text = shaped(title, cx);
                if width < 200. {
                    assert!(bounds.right() < px(width), "{title:?} overflows {bounds:?}");
                } else {
                    assert!(
                        bounds.size.width >= text,
                        "at {width}px {title:?} got {:?} of {text:?}",
                        bounds.size.width
                    );
                }
            }
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn suggestions_list_favorites_then_event_matches_up_to_three() {
        let library = Library {
            templates: vec![
                template(
                    "default-project-kickoff",
                    "Project Kickoff",
                    false,
                    &["Goals"],
                ),
                template("default-daily-standup", "Daily Standup", false, &["Today"]),
                template(
                    "default-one-on-one-meeting",
                    "1:1 Meeting",
                    false,
                    &["Updates"],
                ),
                template(
                    "default-sales-discovery-call",
                    "Sales Discovery Call",
                    false,
                    &["Pain"],
                ),
                template("favorite", "Weekly sync", true, &["Highlights"]),
                template("empty", "Empty", true, &[" "]),
                template("a-other", "Another", false, &["Notes"]),
            ],
            ..Library::default()
        };
        assert_eq!(
            ids(&memo_templates(&library, "", 0)),
            [
                "favorite",
                "default-project-kickoff",
                "default-daily-standup"
            ]
        );
        assert_eq!(
            ids(&memo_templates(&library, "Customer demo", 2)),
            [
                "favorite",
                "default-sales-discovery-call",
                "default-one-on-one-meeting"
            ]
        );
        assert_eq!(
            memo_templates(&library, "our 1:1", 0)[1].id.as_ref(),
            "default-one-on-one-meeting"
        );
        let only_favorite = Library {
            templates: vec![template("favorite", "Weekly sync", true, &["Highlights"])],
            ..Library::default()
        };
        assert_eq!(ids(&memo_templates(&only_favorite, "", 0)), ["favorite"]);
    }
}
