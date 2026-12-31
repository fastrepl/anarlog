use std::{f32::consts::PI, time::Duration};

use gpui::{
    Animation, AnimationExt, App, Context, FocusHandle, Hsla, Svg, Task, Transformation, Window,
    div, prelude::*, px, rgb, size, svg,
};
use serde_json::json;

use super::{navigation::Route, shell::WorkspaceView};
use crate::product::controls::wrapping_label;
use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant, raised_shadow};
use crate::ui::theme::{Theme, is_dark, radius, theme};
use crate::ui::wrapped_text::wrapped_text;

pub(super) const REPOSITORY: &str = "https://github.com/fastrepl/anarlog";
const ANSWERED_KEY: &str = "github_star_prompt_answered";
const STAR: &str = "catalog/StarIcon.svg";
const STAR_FILLED: &str = "workspace/StarIconFilled.svg";
const HOVER_POP: Duration = Duration::from_millis(260);
const STARRING: Duration = Duration::from_millis(420);
const SPARKS: [(f32, f32); 4] = [(-1., -1.), (1., -1.), (-1., 1.), (1., 1.)];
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
    due: Option<bool>,
    shown: bool,
    capturing: bool,
    hovered: bool,
    hovers: usize,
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

    pub(super) fn watch_star_prompt(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let answered =
                crate::product::local::data::setting_value(&runtime, ANSWERED_KEY.into()).await;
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

    fn star(&mut self, cx: &mut Context<Self>) {
        if self.star_prompt.starring.is_some() || self.star_prompt.due != Some(true) {
            return;
        }
        crate::telemetry::track("github_star_prompt_clicked", &[]);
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

    fn answer_star_prompt(&mut self, star: bool, cx: &mut Context<Self>) {
        if self.star_prompt.due != Some(true) {
            return;
        }
        self.star_prompt.due = Some(false);
        self.star_prompt.watch.cancel();
        if star {
            cx.open_url(REPOSITORY);
        } else if self.star_prompt.starring.is_none() {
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

    pub(super) fn step_tab(
        &mut self,
        back: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let sidebar = self.new_folder_focus.is_rendered(window);
        let failure = &self.library_failure_focus;
        let stops: Vec<FocusHandle> = [
            Some(&self.focus),
            Some(&self.star_prompt.star),
            Some(&self.star_prompt.dismiss),
            failure.is_rendered(window).then_some(&self.startup_retry),
            Some(&self.new_folder_focus),
        ]
        .into_iter()
        .flatten()
        .filter(|stop| stop.is_rendered(window))
        .cloned()
        .collect();
        let focused = stops.iter().position(|stop| stop.is_focused(window));
        let Some(index) = focused.or(failure.is_focused(window).then_some(0)) else {
            if !sidebar || !self.library.read(cx).at_tab_edge(back, window) {
                return false;
            }
            if back {
                window.focus_prev(cx);
            } else {
                self.focus.focus(window, cx);
            }
            return true;
        };
        let edge = if back { 0 } else { stops.len() - 1 };
        if index == edge && (back || !sidebar) && self.tab_to_note_text(window, cx) {
            return true;
        }
        if stops.len() == 1 {
            return !self.page_covered(window, cx)
                && self
                    .library
                    .update(cx, |library, cx| library.focus_header(window, cx));
        }
        if sidebar && !back && index == edge {
            window.focus_next(cx);
            if self.note.read(cx).text_is_focused(window, cx) {
                self.tab_to_note_text(window, cx);
            }
        } else {
            let step = if back { stops.len() - 1 } else { 1 };
            stops[(index + step) % stops.len()].focus(window, cx);
        }
        true
    }

    fn tab_to_note_text(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        matches!(self.current_route(), Route::Session(_))
            && self.pending.is_none()
            && self.pending_create.is_none()
            && self
                .note
                .update(cx, |note, cx| note.tab_to_text(window, cx))
    }

    pub(super) fn shows_star_prompt(&self) -> bool {
        self.star_prompt.due == Some(true)
            && !self.star_prompt.capturing
            && self.recording.is_empty()
    }

    pub(super) fn star_prompt_card(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.shows_star_prompt() {
            return None;
        }
        if !self.star_prompt.star.is_rendered(window) {
            self.star_prompt.hovered = false;
        }
        if !self.star_prompt.shown {
            self.star_prompt.shown = true;
            crate::telemetry::track("github_star_prompt_shown", &[]);
        }
        let colors = theme(window);
        let inverse = if is_dark(window) {
            Theme::light()
        } else {
            Theme::dark()
        };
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
                        .flex_wrap()
                        .items_center()
                        .gap_x_3()
                        .gap_y_2()
                        .child(
                            div()
                                .flex_1()
                                .flex_basis(px(180.))
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(px(20.))
                                        .font(crate::ui::theme::heading_font())
                                        .text_color(colors.foreground)
                                        .child(wrapped_text(title.text)),
                                )
                                .child(
                                    div()
                                        .id("github-star-prompt-body")
                                        .a11y_text(body.text)
                                        .a11y_language(body.locale)
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(colors.muted_foreground)
                                        .child(wrapped_text(body.text)),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .max_w_full()
                                .p(px(2.))
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(
                                    if self.star_prompt.star.is_focused(window)
                                        && window.last_input_was_keyboard()
                                        && self.star_prompt.starring.is_none()
                                    {
                                        colors.ring
                                    } else {
                                        gpui::transparent_black()
                                    },
                                )
                                .child(
                                    wrapping_label(
                                        Button::new(
                                            "github-star-prompt-star",
                                            ButtonVariant::Raised,
                                            &inverse,
                                        )
                                        .child(self.star_icon(inverse.foreground, window)),
                                        star.text,
                                    )
                                    .shadow(raised_shadow(colors))
                                    .text_color(inverse.foreground)
                                    .debug_selector(|| "github-star-prompt-star".into())
                                    .track_focus(&self.star_prompt.star)
                                    .a11y_language(star.locale)
                                    .px(px(11.))
                                    .gap_1p5()
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        this.hover_star(*hovered, cx)
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| this.star(cx))),
                                ),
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

    fn star_icon(&self, rest: Hsla, window: &Window) -> gpui::AnyElement {
        let StarPrompt {
            hovered, hovers, ..
        } = self.star_prompt;
        let starring = self.star_prompt.starring.is_some();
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
        let header = cx.debug_bounds("home-header").unwrap();
        let title_bar = cx.update(|_, cx| crate::zoom::title_bar_height(cx));
        assert_eq!(
            (header.top(), header.size.height),
            (gpui::px(0.), title_bar)
        );
        assert!(cx.debug_bounds("github-star-prompt").unwrap().top() >= header.bottom());

        workspace.update(cx, |workspace, cx| {
            workspace.set_recording(SessionId(recording.as_str().into()), true, cx)
        });
        assert!(!card(cx), "the card never shows while a meeting records");
        assert_eq!(cx.debug_bounds("home-header"), Some(header));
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

    #[gpui::test]
    fn star_prompt_answers_from_the_keyboard(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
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

    #[gpui::test]
    fn star_prompt_stays_answered_after_a_relaunch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let shown = "github_star_prompt_shown";
        let clicked = "github_star_prompt_clicked";
        let dismissed = "github_star_prompt_dismissed";
        for (case, steps, reduce_motion, events, opens) in [
            (
                "dismiss",
                &["dismiss"][..],
                false,
                vec![shown, dismissed],
                None,
            ),
            (
                "dismiss while starring",
                &["star", "dismiss"][..],
                false,
                vec![shown, clicked],
                None,
            ),
            (
                "repeat presses, then dismiss while starring",
                &["star", "star", "enter", "space", "dismiss"][..],
                false,
                vec![shown, clicked],
                None,
            ),
            (
                "close the workspace while starring",
                &["star", "close"][..],
                false,
                vec![shown, clicked],
                None,
            ),
            (
                "star",
                &["star", "star", "enter", "space"][..],
                false,
                vec![shown, clicked],
                Some(REPOSITORY),
            ),
            (
                "star with reduced motion",
                &["star", "star"][..],
                true,
                vec![shown, clicked],
                Some(REPOSITORY),
            ),
            (
                "share usage data turned on while starring",
                &["sharing off", "star", "sharing on"][..],
                false,
                vec![shown],
                Some(REPOSITORY),
            ),
            (
                "share usage data turned off while starring",
                &["star", "sharing off"][..],
                false,
                vec![shown, clicked],
                Some(REPOSITORY),
            ),
        ] {
            let mut app = cx.new_app();
            let cx = &mut app;
            cx.update(crate::ui::theme::UiFonts::init);
            cx.update(|cx| cx.set_reduce_motion(reduce_motion));
            crate::telemetry::set_thread_telemetry(true);
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = start(directory.path());
            for title in ["Standup", "Planning", "Retro"] {
                finished(&runtime, title);
            }
            tracked();
            let closed = steps.contains(&"close");
            {
                let (_, cx) = open(cx, &runtime, ready);
                assert!(card(cx), "{case}");
                let star = cx.debug_bounds("github-star-prompt-star").unwrap().center();
                let dismiss = cx
                    .debug_bounds("github-star-prompt-dismiss")
                    .unwrap()
                    .center();
                for (index, step) in steps.iter().enumerate() {
                    match *step {
                        "star" => cx.simulate_click(star, Modifiers::none()),
                        "dismiss" => cx.simulate_click(dismiss, Modifiers::none()),
                        "enter" | "space" => press(cx, step),
                        "close" => cx.update(|window, _| window.remove_window()),
                        "sharing off" => crate::telemetry::set_thread_telemetry(false),
                        "sharing on" => crate::telemetry::set_thread_telemetry(true),
                        _ => unreachable!(),
                    }
                    if index == 0 && *step == "star" && !reduce_motion {
                        assert!(card(cx), "{case}: the card stays while the star animates");
                        assert_eq!(cx.opened_url(), None, "{case}");
                    }
                }
                finish_starring(cx);
                if !closed {
                    assert!(!card(cx), "{case}");
                }
                assert_eq!(cx.opened_url().as_deref(), opens, "{case}");
                assert_eq!(tracked(), events, "{case}");
                if closed {
                    assert!(!answered(&runtime), "{case}");
                } else {
                    wait_until(cx.executor(), "the stored answer", || answered(&runtime));
                }
                shut_down(&runtime, cx);
            }
            crate::telemetry::set_thread_telemetry(true);
            let (runtime, ready) = start(directory.path());
            let (workspace, cx) = open(cx, &runtime, ready);
            assert_eq!(
                workspace.read_with(cx, |workspace, _| workspace.star_prompt.due),
                Some(closed),
                "{case}"
            );
            assert_eq!(
                card(cx),
                closed,
                "{case}: only an unfinished star asks again"
            );
            assert_eq!(
                tracked(),
                if closed { vec![shown] } else { vec![] },
                "{case}"
            );
            shut_down(&runtime, cx);
            app.quit();
        }
    }

    fn answered(runtime: &RuntimeHandle) -> bool {
        block_on(crate::product::local::data::setting_value(
            runtime,
            super::ANSWERED_KEY.into(),
        ))
        .unwrap()
        .is_some()
    }

    fn tracked() -> Vec<String> {
        crate::telemetry::take_tracked()
            .into_iter()
            .filter(|event| event.starts_with("github_star_prompt"))
            .collect()
    }

    fn press(cx: &mut VisualTestContext, key: &'static str) {
        let keystroke = Keystroke::parse(key).unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
    }
}
