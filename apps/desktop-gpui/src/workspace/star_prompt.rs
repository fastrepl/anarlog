//! Home's one-time request for a GitHub star once a few meetings are finished. Starring or
//! dismissing it retires it for good, and it never shows while a capture starts, records or
//! saves.

use gpui::{App, Context, FocusHandle, KeyDownEvent, Window, div, prelude::*, px, svg};
use serde_json::json;

use super::shell::WorkspaceView;
use crate::ui::a11y::Accessible;
use crate::ui::theme::{MEDIUM, is_dark, radius, theme};

pub(super) const REPOSITORY: &str = "https://github.com/fastrepl/anarlog";
/// Set once the card is starred or dismissed.
const ANSWERED_KEY: &str = "github_star_prompt_answered";
/// Whether three meetings finished recording or have a written summary or template note, leaving
/// out deleted ones and the onboarding demo. A summary that failed or was cancelled before any
/// text arrived stays an empty document, so it doesn't count. It stops counting at three.
const DUE_SQL: &str = "SELECT COUNT(*) >= 3 AS due FROM (
  SELECT 1 FROM sessions AS session
  WHERE session.deleted_at IS NULL
    AND COALESCE(CASE WHEN json_valid(session.event_json)
      THEN json_extract(session.event_json, '$.tracking_id') END, '') != 'anarlog-onboarding-demo-v1'
    AND (
      EXISTS (SELECT 1 FROM transcripts AS transcript WHERE transcript.session_id = session.id
        AND transcript.deleted_at IS NULL AND transcript.ended_at_ms IS NOT NULL)
      OR EXISTS (SELECT 1 FROM session_documents AS document WHERE document.session_id = session.id
        AND document.deleted_at IS NULL AND document.kind IN ('summary', 'template_output')
        AND CASE WHEN document.body_format = 'prosemirror_json' AND json_valid(document.body)
          THEN EXISTS (SELECT 1 FROM json_tree(document.body) WHERE key = 'text' AND trim(value) != '')
          ELSE trim(document.body) != '' END)
    )
  LIMIT 3
)";

pub(super) struct StarPrompt {
    /// `None` until read; once true it stays so for the launch, until answered.
    due: Option<bool>,
    /// `github_star_prompt_shown` went out this launch.
    shown: bool,
    /// A capture is starting, recording or saving.
    capturing: bool,
    star: FocusHandle,
    dismiss: FocusHandle,
    pub(super) watch: desktop_runtime::CancellationToken,
}

impl StarPrompt {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            due: None,
            shown: false,
            capturing: false,
            star: cx.focus_handle().tab_stop(true),
            dismiss: cx.focus_handle().tab_stop(true),
            watch: Default::default(),
        }
    }
}

impl WorkspaceView {
    pub fn set_capturing(&mut self, capturing: bool, cx: &mut Context<Self>) {
        if self.star_prompt.capturing != capturing {
            self.star_prompt.capturing = capturing;
            cx.notify();
        }
    }

    /// Follows the finished meetings until the card is due, unless it was already answered.
    pub(super) fn watch_star_prompt(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let answered =
                crate::product::local::data::setting_value(&runtime, ANSWERED_KEY.into()).await;
            // A stored answer that can't be read may be a dismissal, so it never asks.
            if !matches!(answered, Ok(None)) {
                let _ = this.update(cx, |this, cx| {
                    this.star_prompt.due = Some(false);
                    cx.notify();
                });
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let watch = this.star_prompt.watch.clone();
                super::resource_list::watch(&runtime, DUE_SQL, watch, cx, |this, rows, cx| {
                    let Ok(rows) = rows else {
                        return;
                    };
                    let due = rows.first().and_then(|row| row["due"].as_i64()) == Some(1);
                    if due {
                        this.star_prompt.watch.cancel();
                    }
                    this.star_prompt.due = Some(due);
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn answer_star_prompt(&mut self, star: bool, cx: &mut Context<Self>) {
        self.star_prompt.due = Some(false);
        self.star_prompt.watch.cancel();
        if star {
            crate::telemetry::track("github_star_prompt_clicked", &[]);
            cx.open_url(REPOSITORY);
        } else {
            crate::telemetry::track("github_star_prompt_dismissed", &[]);
        }
        let write = self.runtime.submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
                    vec![json!(ANSWERED_KEY), json!("true")],
                )
                .await
                .map(|_| ())
                .map_err(super::mutations::failure)
        });
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = async { write?.receive().await }.await {
                    tracing::warn!(%error, "the GitHub star prompt's answer was not saved");
                }
            })
            .detach();
        cx.notify();
    }

    /// While the card is on screen, Tab from the workspace's own focus reaches Star, then Dismiss,
    /// then hands the keyboard back; Shift-Tab goes the other way. Tab that bubbles up from
    /// anything else, such as the search dialog covering the card, is left alone.
    pub(super) fn tab_through_star_prompt(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let StarPrompt { star, dismiss, .. } = &self.star_prompt;
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || !star.is_rendered(window)
        {
            return;
        }
        let (first, last) = if modifiers.shift {
            (dismiss, star)
        } else {
            (star, dismiss)
        };
        let next = if first.is_focused(window) {
            last.clone()
        } else if last.is_focused(window) {
            self.focus.clone()
        } else if self.focus.is_focused(window) {
            first.clone()
        } else {
            return;
        };
        next.focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    /// The card above Home's timeline, while it is due and no capture is under way.
    pub(super) fn star_prompt_card(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if self.star_prompt.due != Some(true)
            || self.star_prompt.capturing
            || !self.recording.is_empty()
        {
            return None;
        }
        if !self.star_prompt.shown {
            self.star_prompt.shown = true;
            crate::telemetry::track("github_star_prompt_shown", &[]);
        }
        let colors = theme(window);
        let title = crate::i18n::t_resolved("Enjoying Anarlog?", cx);
        let body = crate::i18n::t_resolved("Give us a star on GitHub to let us know.", cx);
        let star = crate::i18n::t_resolved("Star on GitHub", cx);
        let dismiss = crate::i18n::t_resolved("Dismiss", cx);
        Some(
            div()
                .id("github-star-prompt")
                .debug_selector(|| "github-star-prompt".into())
                .a11y_group(gpui::Role::Group, title.text)
                .a11y_language(title.locale)
                .w_full()
                .mb_2()
                .flex()
                .items_center()
                .gap_3()
                .pl_4()
                .pr_2()
                .py_3()
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.border)
                .bg(if is_dark(window) {
                    colors.muted
                } else {
                    colors.card
                })
                .child(
                    svg()
                        .path("product/GithubLogo.svg")
                        .size(px(20.))
                        .flex_shrink_0()
                        .text_color(colors.foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .font_weight(MEDIUM)
                                .text_color(colors.foreground)
                                .child(title.text),
                        )
                        .child(
                            div()
                                .id("github-star-prompt-body")
                                .a11y_text(body.text)
                                .a11y_language(body.locale)
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .child(body.text),
                        ),
                )
                .child(
                    // The focus ring sits outside the filled button, where it contrasts.
                    div()
                        .flex_shrink_0()
                        .p(px(2.))
                        .rounded(radius::FULL)
                        .border_1()
                        .border_color(if self.star_prompt.star.is_focused(window) {
                            colors.ring
                        } else {
                            gpui::transparent_black()
                        })
                        .child(
                            div()
                                .id("github-star-prompt-star")
                                .debug_selector(|| "github-star-prompt-star".into())
                                .track_focus(&self.star_prompt.star)
                                .a11y_button(star.text)
                                .a11y_language(star.locale)
                                .h(px(28.))
                                .px_3()
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .text_xs()
                                .line_height(px(16.))
                                .font_weight(MEDIUM)
                                .cursor_pointer()
                                .bg(colors.foreground)
                                .text_color(colors.background)
                                .hover(|style| style.bg(colors.foreground.opacity(0.9)))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.answer_star_prompt(true, cx)),
                                )
                                .child(star.text),
                        ),
                )
                .child(
                    div()
                        .id("github-star-prompt-dismiss")
                        .debug_selector(|| "github-star-prompt-dismiss".into())
                        .track_focus(&self.star_prompt.dismiss)
                        .a11y_button(dismiss.text)
                        .a11y_language(dismiss.locale)
                        .flex_shrink_0()
                        .size_7()
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .border_1()
                        .border_color(if self.star_prompt.dismiss.is_focused(window) {
                            colors.ring
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|style| style.bg(colors.accent))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_star_prompt(false, cx)))
                        .child(
                            svg()
                                .path("product/XIcon.svg")
                                .size(px(14.))
                                .text_color(colors.muted_foreground),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use desktop_runtime::{Profile, Reply, RuntimeHandle, RuntimeState, SessionId};
    use futures::executor::block_on;
    use gpui::{
        Entity, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext,
    };
    use serde_json::{Value, json};

    use super::{REPOSITORY, WorkspaceView};
    use crate::contracts::LaneContext;

    fn start(directory: &Path) -> (RuntimeHandle, Reply<()>) {
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.join("library.sqlite"),
        })
        .unwrap();
        for _ in 0..2000 {
            if matches!(*runtime.state().borrow(), RuntimeState::Ready) {
                return (runtime, ready);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the runtime did not start");
    }

    fn execute(runtime: &RuntimeHandle, sql: &'static str, params: Vec<Value>) {
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), params)
                    .await
                    .map(|_| ())
                    .map_err(super::super::mutations::failure)
            })
            .unwrap();
        block_on(reply.receive()).unwrap();
    }

    fn note(runtime: &RuntimeHandle, title: &str) -> String {
        let open = block_on(runtime.create_note(title.into()).unwrap().receive()).unwrap();
        open.summary.id.0.to_string()
    }

    /// A note whose recording ended.
    fn finished(runtime: &RuntimeHandle, title: &str) -> String {
        let session = note(runtime, title);
        execute(
            runtime,
            "INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms) VALUES (?1 || '-transcript', ?1, 0, 60000)",
            vec![json!(session)],
        );
        session
    }

    fn open<'a>(
        cx: &'a mut TestAppContext,
        runtime: &RuntimeHandle,
        ready: Reply<()>,
    ) -> (Entity<WorkspaceView>, &'a mut VisualTestContext) {
        let lane = LaneContext {
            runtime: runtime.clone(),
        };
        let (workspace, cx) =
            cx.add_window_view(|window, cx| WorkspaceView::new(lane, ready, window, cx));
        settle(cx, |cx| {
            workspace.read_with(cx, |workspace, _| workspace.star_prompt.due.is_some())
        });
        (workspace, cx)
    }

    fn settle(cx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
        for _ in 0..2000 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out");
    }

    fn card(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds("github-star-prompt").is_some()
    }

    /// Shuts the runtime down on another thread while GPUI's tasks keep running.
    fn shut_down(runtime: &RuntimeHandle, cx: &mut VisualTestContext) {
        let (done, result) = std::sync::mpsc::channel();
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            let _ = done.send(block_on(runtime.shutdown()));
        });
        settle(cx, |_| result.try_recv().is_ok_and(|result| result.is_ok()));
    }

    /// Typed notes, the onboarding demo, deleted meetings, a recording still running and a summary
    /// that never got its text don't count toward the three finished meetings, and a capture
    /// starting, recording or saving hides the card.
    #[gpui::test]
    fn star_prompt_waits_for_the_third_finished_meeting_and_hides_while_recording(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = start(directory.path());
        note(&runtime, "Typed only");
        let demo = finished(&runtime, "Welcome to Anarlog");
        execute(
            &runtime,
            "UPDATE sessions SET event_json = ?1 WHERE id = ?2",
            vec![
                json!(json!({ "tracking_id": "anarlog-onboarding-demo-v1" }).to_string()),
                json!(demo),
            ],
        );
        let deleted = finished(&runtime, "Deleted sync");
        execute(
            &runtime,
            "UPDATE sessions SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
            vec![json!(deleted)],
        );
        let recording = note(&runtime, "Still recording");
        execute(
            &runtime,
            "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?1 || '-transcript', ?1, 0)",
            vec![json!(recording)],
        );
        let unwritten = note(&runtime, "Summary that failed");
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body) VALUES (?1 || '-summary', ?1, 'summary', '{\"type\":\"doc\",\"content\":[]}')",
            vec![json!(unwritten)],
        );
        finished(&runtime, "Standup");
        let summarized = note(&runtime, "Planning");
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body) VALUES (?1 || '-summary', ?1, 'summary', '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Ship the beta\"}]}]}')",
            vec![json!(summarized)],
        );

        let (workspace, cx) = open(cx, &runtime, ready);
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.star_prompt.due),
            Some(false)
        );
        assert!(!card(cx));

        finished(&runtime, "Retro");
        settle(cx, card);

        workspace.update(cx, |workspace, cx| {
            workspace.set_recording(SessionId(recording.as_str().into()), true, cx)
        });
        assert!(!card(cx), "the card never shows while a meeting records");
        workspace.update(cx, |workspace, cx| {
            workspace.set_recording(SessionId(recording.as_str().into()), false, cx)
        });
        assert!(card(cx));
        workspace.update(cx, |workspace, cx| workspace.set_capturing(true, cx));
        assert!(!card(cx), "nor while a capture starts or saves");
        workspace.update(cx, |workspace, cx| workspace.set_capturing(false, cx));
        assert!(card(cx));
        shut_down(&runtime, cx);
    }

    /// Without a mouse, Tab reaches Star and Dismiss from the workspace and back, and Space or
    /// Enter answers. Tab inside the search dialog never reaches the card behind it.
    #[gpui::test]
    fn star_prompt_answers_from_the_keyboard(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        // Dismiss first: the test platform keeps the last opened URL.
        for (target, key, opens) in [
            ("dismiss", "space", None),
            ("star", "enter", Some(REPOSITORY)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = start(directory.path());
            for title in ["Standup", "Planning", "Retro"] {
                finished(&runtime, title);
            }
            let (workspace, cx) = open(cx, &runtime, ready);
            settle(cx, card);
            let focused = |cx: &mut VisualTestContext| {
                workspace.update_in(cx, |workspace, window, _| {
                    [
                        ("star", &workspace.star_prompt.star),
                        ("dismiss", &workspace.star_prompt.dismiss),
                        ("workspace", &workspace.focus),
                    ]
                    .into_iter()
                    .find(|(_, focus)| focus.is_focused(window))
                    .map(|(name, _)| name)
                })
            };
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.show_picker(window, cx)
            });
            assert!(card(cx));
            cx.simulate_keystrokes("tab");
            assert_eq!(focused(cx), None, "Tab stays in the search dialog");
            cx.simulate_keystrokes("escape");
            assert!(!workspace.read_with(cx, |workspace, _| workspace.picker_open));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.focus.focus(window, cx)
            });
            for (keys, expected) in [
                ("tab", "star"),
                ("tab", "dismiss"),
                ("tab", "workspace"),
                ("shift-tab", "dismiss"),
                ("shift-tab", "star"),
                ("tab", "dismiss"),
            ] {
                cx.simulate_keystrokes(keys);
                assert_eq!(focused(cx), Some(expected), "{keys}");
            }
            if target == "star" {
                cx.simulate_keystrokes("shift-tab");
                assert_eq!(focused(cx), Some("star"));
            }
            assert!(card(cx));
            let keystroke = Keystroke::parse(key).unwrap();
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(KeyUpEvent { keystroke });
            assert!(!card(cx), "{target}");
            assert_eq!(cx.opened_url().as_deref(), opens, "{target}");
            shut_down(&runtime, cx);
        }
    }

    /// Starring or dismissing the card retires it, and a relaunch doesn't bring it back.
    #[gpui::test]
    fn star_prompt_stays_answered_after_a_relaunch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        // Dismiss first: the test platform keeps the last opened URL.
        for (button, opens) in [
            ("github-star-prompt-dismiss", None),
            ("github-star-prompt-star", Some(REPOSITORY)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = start(directory.path());
            for title in ["Standup", "Planning", "Retro"] {
                finished(&runtime, title);
            }
            {
                let (_, cx) = open(cx, &runtime, ready);
                assert!(card(cx), "{button}");
                let bounds = cx.debug_bounds(button).unwrap();
                cx.simulate_click(bounds.center(), Modifiers::none());
                assert!(!card(cx), "{button}");
                assert_eq!(cx.opened_url().as_deref(), opens, "{button}");
                shut_down(&runtime, cx);
            }
            let (runtime, ready) = start(directory.path());
            let (workspace, cx) = open(cx, &runtime, ready);
            assert_eq!(
                workspace.read_with(cx, |workspace, _| workspace.star_prompt.due),
                Some(false),
                "{button}"
            );
            assert!(!card(cx), "{button}");
            shut_down(&runtime, cx);
        }
    }
}
