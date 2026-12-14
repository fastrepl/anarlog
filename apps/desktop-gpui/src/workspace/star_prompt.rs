//! Home's one-time request for a GitHub star once a few meetings are finished. Starring or
//! dismissing it retires it for good, and it never shows while a capture starts, records or
//! saves.

use std::{f32::consts::PI, time::Duration};

use gpui::{
    Animation, AnimationExt, App, Context, FocusHandle, Hsla, KeyDownEvent, Svg, Task,
    Transformation, Window, div, prelude::*, px, rgb, size, svg,
};
use serde_json::json;

use super::shell::WorkspaceView;
use crate::ui::a11y::Accessible;
use crate::ui::theme::{MEDIUM, is_dark, radius, theme};

pub(super) const REPOSITORY: &str = "https://github.com/fastrepl/anarlog";
/// Set once the card is starred or dismissed.
const ANSWERED_KEY: &str = "github_star_prompt_answered";
/// The star that leads Star on GitHub: an outline at rest, filled while hovered or starring.
const STAR: &str = "catalog/StarIcon.svg";
const STAR_FILLED: &str = "workspace/StarIconFilled.svg";
/// The star filling in with a small pop when the pointer reaches Star on GitHub.
const HOVER_POP: Duration = Duration::from_millis(260);
/// Starring: a bigger pop while small stars fly out, after which GitHub opens.
const STARRING: Duration = Duration::from_millis(420);
/// Directions the small stars fly while starring, from the star's centre.
const SPARKS: [(f32, f32); 4] = [(-1., -1.), (1., -1.), (-1., 1.), (1., 1.)];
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
    /// The pointer is over Star on GitHub, and how many times it has arrived, so each arrival
    /// replays the fill-in.
    hovered: bool,
    hovers: usize,
    /// Star on GitHub was pressed: its animation plays, then this stars.
    starring: Option<Task<()>>,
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
            hovered: false,
            hovers: 0,
            starring: None,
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

    /// Plays the starring animation, then stars. With reduced motion it stars at once.
    fn star(&mut self, cx: &mut Context<Self>) {
        if self.star_prompt.starring.is_some() {
            return;
        }
        if cx.reduce_motion() {
            self.answer_star_prompt(true, cx);
            return;
        }
        self.star_prompt.starring = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STARRING).await;
            let _ = this.update(cx, |this, cx| this.answer_star_prompt(true, cx));
        }));
        cx.notify();
    }

    fn hover_star(&mut self, hovered: bool, cx: &mut Context<Self>) {
        let prompt = &mut self.star_prompt;
        if hovered && !prompt.hovered {
            prompt.hovers += 1;
        }
        prompt.hovered = hovered;
        cx.notify();
    }

    /// The first answer wins, so a dismissal while starring keeps GitHub closed.
    fn answer_star_prompt(&mut self, star: bool, cx: &mut Context<Self>) {
        if self.star_prompt.due != Some(true) {
            return;
        }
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
        // Hover only reports changes, so a card coming back after a capture or another page starts
        // unhovered, as its new hover listener does.
        if !self.star_prompt.star.is_rendered(window) {
            self.star_prompt.hovered = false;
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
                    // The focus ring sits outside the filled button, where it contrasts, and
                    // makes way for the starring animation that a click also focuses.
                    div()
                        .flex_shrink_0()
                        .p(px(2.))
                        .rounded(radius::FULL)
                        .border_1()
                        .border_color(
                            if self.star_prompt.star.is_focused(window)
                                && self.star_prompt.starring.is_none()
                            {
                                colors.ring
                            } else {
                                gpui::transparent_black()
                            },
                        )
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
                                .gap_1p5()
                                .text_xs()
                                .line_height(px(16.))
                                .font_weight(MEDIUM)
                                .cursor_pointer()
                                .bg(colors.foreground)
                                .text_color(colors.background)
                                .hover(|style| style.bg(colors.foreground.opacity(0.9)))
                                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                    this.hover_star(*hovered, cx)
                                }))
                                .on_click(cx.listener(|this, _, _, cx| this.star(cx)))
                                .child(self.star_icon(colors.background, window))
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

    /// Star on GitHub's leading star. Every motion runs once and settles on its end state, which
    /// GPUI shows straight away while motion is reduced.
    fn star_icon(&self, rest: Hsla, window: &Window) -> gpui::AnyElement {
        let StarPrompt {
            hovered, hovers, ..
        } = self.star_prompt;
        let starring = self.star_prompt.starring.is_some();
        // The button inverts the theme, so the lighter amber sits on the dark button.
        let amber: Hsla = if is_dark(window) {
            rgb(0xd97706)
        } else {
            rgb(0xfbbf24)
        }
        .into();
        let icon = div().relative().size(px(14.)).flex_shrink_0();
        if starring {
            icon.with_animation(
                "github-star-prompt-starring",
                Animation::new(STARRING),
                move |icon, delta| {
                    let reach = 1. - (1. - delta).powi(3);
                    icon.child(star_glyph(STAR_FILLED, amber, pop(delta, 0.45)))
                        .children(SPARKS.map(|(x, y)| {
                            svg()
                                .path(STAR_FILLED)
                                .absolute()
                                .size(px(5.))
                                .left(px(4.5 + x * (4. + 6. * reach)))
                                .top(px(4.5 + y * (4. + 6. * reach)))
                                .text_color(
                                    amber.opacity((delta * 6.).min(1.) * (1. - delta * delta)),
                                )
                        }))
                },
            )
            .into_any_element()
        } else if hovered {
            icon.with_animation(
                ("github-star-prompt-hover", hovers),
                Animation::new(HOVER_POP),
                move |icon, delta| {
                    icon.child(star_glyph(STAR, rest.opacity(1. - delta), 1.))
                        .child(star_glyph(
                            STAR_FILLED,
                            amber.opacity(delta),
                            pop(delta, 0.25),
                        ))
                },
            )
            .into_any_element()
        } else {
            icon.child(star_glyph(STAR, rest, 1.)).into_any_element()
        }
    }
}

fn star_glyph(path: &'static str, color: Hsla, scale: f32) -> Svg {
    svg()
        .path(path)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .text_color(color)
        .with_transformation(Transformation::scale(size(scale, scale)))
}

/// Grows by `amount` and settles back over the animation.
fn pop(delta: f32, amount: f32) -> f32 {
    1. + amount * (PI * delta).sin()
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

    use super::{REPOSITORY, STARRING, WorkspaceView};
    use crate::contracts::LaneContext;
    use crate::test_support::wait_until;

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
        wait_until(cx.executor(), "the star prompt's due state load", || {
            workspace.read_with(cx, |workspace, _| workspace.star_prompt.due.is_some())
        });
        (workspace, cx)
    }

    fn card(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds("github-star-prompt").is_some()
    }

    fn finish_starring(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(STARRING);
        cx.run_until_parked();
    }

    /// Shuts the runtime down on another thread while GPUI's tasks keep running.
    fn shut_down(runtime: &RuntimeHandle, cx: &mut VisualTestContext) {
        let (done, result) = std::sync::mpsc::channel();
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            let _ = done.send(block_on(runtime.shutdown()));
        });
        wait_until(cx.executor(), "the runtime shut down", || {
            result.try_recv().is_ok_and(|result| result.is_ok())
        });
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
        wait_until(cx.executor(), "the star prompt card", || card(cx));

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
            wait_until(cx.executor(), "the star prompt card", || card(cx));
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
            finish_starring(cx);
            assert!(!card(cx), "{target}");
            assert_eq!(cx.opened_url().as_deref(), opens, "{target}");
            shut_down(&runtime, cx);
        }
    }

    /// Star on GitHub plays its starring animation before GitHub opens, opens it at once while
    /// motion is reduced, and a dismissal during the animation keeps GitHub closed.
    #[gpui::test]
    fn star_prompt_stars_after_its_animation_unless_dismissed_or_motion_is_reduced(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        // The dismissal first: the test platform keeps the last opened URL.
        for (reduce_motion, dismiss) in [(false, true), (false, false), (true, false)] {
            let case = format!("reduce_motion: {reduce_motion}, dismiss: {dismiss}");
            cx.update(|cx| cx.set_reduce_motion(reduce_motion));
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = start(directory.path());
            for title in ["Standup", "Planning", "Retro"] {
                finished(&runtime, title);
            }
            let (_, cx) = open(cx, &runtime, ready);
            wait_until(cx.executor(), "the star prompt card", || card(cx));
            let bounds = cx.debug_bounds("github-star-prompt-star").unwrap();
            cx.simulate_click(bounds.center(), Modifiers::none());
            if !reduce_motion {
                assert!(card(cx), "the card stays while the star animates");
                assert_eq!(cx.opened_url(), None);
                if dismiss {
                    let bounds = cx.debug_bounds("github-star-prompt-dismiss").unwrap();
                    cx.simulate_click(bounds.center(), Modifiers::none());
                }
                finish_starring(cx);
            }
            assert!(!card(cx), "{case}");
            assert_eq!(
                cx.opened_url().as_deref(),
                (!dismiss).then_some(REPOSITORY),
                "{case}"
            );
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
                finish_starring(cx);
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
