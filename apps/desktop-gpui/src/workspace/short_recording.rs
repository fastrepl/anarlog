//! "Keep this short recording?" after a meeting recording that was probably started by mistake
//! or left open.
//!
//! When a live capture ends, the application hands its length to
//! [`WorkspaceView::capture_finished`]. A recording of at most [`SHORT_RECORDING_SECS`] seconds
//! or with fewer than [`SHORT_RECORDING_WORDS`] transcript words asks whether to keep it. Until
//! it is answered, the automatic summary and the "After the meeting ends" automations wait;
//! "Keep", Escape or a click outside runs them, "Delete" skips them and deletes the note through
//! the undoable delete.
//!
//! A note that already held an earlier recording is never offered for deletion: the short part
//! belongs to a resumed meeting. When the note has the user's own notes (memo text, images or
//! attachments), the dialog says they will be deleted too.

use std::{collections::VecDeque, time::Duration};

use desktop_runtime::{Result, RuntimeHandle, SessionId};
use gpui::{AnyElement, Context, Window, div, prelude::*, px};
use serde_json::{Value, json};

use super::shell::WorkspaceView;
use crate::{
    meeting::{model::failure, upload::Uploads},
    ui::{a11y::Accessible, theme::theme},
};

/// A recording this long or shorter is offered for deletion.
pub const SHORT_RECORDING_SECS: u64 = 30;
/// A transcript with fewer words is offered for deletion.
pub const SHORT_RECORDING_WORDS: usize = 10;
/// How long before this app noticed the capture its own transcript row may have been created.
const EARLIER_SLACK_MS: i64 = 10_000;

/// What is known about a finished recording.
#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
    /// The recording's length; `None` when this app did not see it start.
    seconds: Option<u64>,
    /// Words across the note's transcripts.
    words: usize,
    /// The note has the user's own memo content or attachments.
    notes: bool,
    /// The note already held a transcript from before this recording.
    earlier: bool,
}

/// The open question for one recording.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Prompt {
    session: SessionId,
    seconds: Option<u64>,
    words: usize,
    notes: bool,
}

fn decide(session: SessionId, facts: &Facts) -> Option<Prompt> {
    let short = facts
        .seconds
        .is_some_and(|seconds| seconds <= SHORT_RECORDING_SECS)
        || facts.words < SHORT_RECORDING_WORDS;
    (!facts.earlier && short).then_some(Prompt {
        session,
        seconds: facts.seconds,
        words: facts.words,
        notes: facts.notes,
    })
}

fn description(prompt: &Prompt, locale: &str) -> String {
    use crate::i18n::{t_static, tf_for};
    let words = if prompt.words == 1 {
        t_static(locale, "1 word").to_owned()
    } else {
        tf_for(
            locale,
            "{count} words",
            &[("count", &prompt.words.to_string())],
        )
    };
    let mut text = match prompt.seconds {
        Some(seconds) => {
            let duration = if seconds == 1 {
                t_static(locale, "1 second").to_owned()
            } else {
                tf_for(
                    locale,
                    "{count} seconds",
                    &[("count", &seconds.to_string())],
                )
            };
            tf_for(
                locale,
                "It's only {duration} and {words}.",
                &[("duration", &duration), ("words", &words)],
            )
        }
        None => tf_for(locale, "It has only {words}.", &[("words", &words)]),
    };
    text.push(' ');
    text.push_str(t_static(
        locale,
        "It may have been started by mistake or left open.",
    ));
    if prompt.notes {
        text.push(' ');
        text.push_str(t_static(locale, "Your notes will be deleted too."));
    }
    text
}

/// Words in stored `words_json` values; a word's text may hold more than one.
fn count_words<'a>(transcripts: impl IntoIterator<Item = &'a str>) -> usize {
    transcripts
        .into_iter()
        .filter_map(|json| serde_json::from_str::<Vec<Value>>(json).ok())
        .flatten()
        .filter_map(|word| {
            word["text"]
                .as_str()
                .map(|text| text.split_whitespace().count())
        })
        .sum()
}

/// Whether a stored memo holds anything the user wrote or added. Any node beyond empty text
/// structure (an image, a mention) counts, so an unknown node errs on "has notes".
fn memo_has_content(body: &str) -> bool {
    const STRUCTURE: [&str; 13] = [
        "doc",
        "paragraph",
        "heading",
        "text",
        "hardBreak",
        "bulletList",
        "orderedList",
        "listItem",
        "taskList",
        "taskItem",
        "blockquote",
        "codeBlock",
        "horizontalRule",
    ];
    fn walk(node: &Value) -> bool {
        let kind = node["type"].as_str().unwrap_or_default();
        if !kind.is_empty() && !STRUCTURE.contains(&kind) {
            return true;
        }
        if node["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
        {
            return true;
        }
        node["content"]
            .as_array()
            .is_some_and(|children| children.iter().any(walk))
    }
    let trimmed = body.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(doc) if doc.is_object() => walk(&doc),
        _ => !trimmed.is_empty(),
    }
}

async fn load_facts(
    runtime: &RuntimeHandle,
    session: SessionId,
    seconds: Option<u64>,
    started_ms: Option<i64>,
) -> Result<Facts> {
    let (transcripts, details) = runtime
        .submit(move |services| async move {
            let transcripts = services
                .executor
                .execute(
                    "SELECT words_json,
                       ?2 IS NOT NULL AND CAST(unixepoch(created_at) AS INTEGER) * 1000 < ?2
                         AS earlier
                     FROM transcripts WHERE session_id = ?1 AND deleted_at IS NULL"
                        .into(),
                    vec![json!(session), json!(started_ms)],
                )
                .await
                .map_err(failure)?;
            let details = services
                .executor
                .execute(
                    "SELECT
                       (SELECT body FROM session_documents WHERE session_id = ?1 AND kind = 'note'
                          AND deleted_at IS NULL
                        ORDER BY id = session_id DESC, created_at, id LIMIT 1) AS memo,
                       EXISTS (SELECT 1 FROM session_attachments WHERE session_id = ?1
                          AND deleted_at IS NULL AND source_type != 'session_audio')
                         AS attachments"
                        .into(),
                    vec![json!(session)],
                )
                .await
                .map_err(failure)?;
            Ok((transcripts, details))
        })?
        .receive()
        .await?;
    let truthy = |value: &Value| value.as_i64().is_some_and(|value| value != 0);
    let detail = details.first().cloned().unwrap_or_default();
    Ok(Facts {
        seconds,
        words: count_words(
            transcripts
                .iter()
                .filter_map(|row| row["words_json"].as_str()),
        ),
        notes: detail["memo"].as_str().is_some_and(memo_has_content)
            || truthy(&detail["attachments"]),
        earlier: transcripts.iter().any(|row| truthy(&row["earlier"])),
    })
}

/// Questions waiting for an answer, oldest first.
#[derive(Default)]
pub(super) struct ShortRecordings {
    prompts: VecDeque<Prompt>,
}

impl ShortRecordings {
    pub(super) fn current(&self) -> Option<&Prompt> {
        self.prompts.front()
    }
}

impl WorkspaceView {
    /// A live capture ended after running for `elapsed` (when this app saw it start): keep it,
    /// or ask first when it is very short.
    pub fn capture_finished(
        &mut self,
        session: SessionId,
        elapsed: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let seconds = elapsed.map(|elapsed| elapsed.as_secs());
        let started_ms = elapsed.map(|elapsed| {
            chrono::Utc::now().timestamp_millis() - elapsed.as_millis() as i64 - EARLIER_SLACK_MS
        });
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let facts = load_facts(&runtime, session.clone(), seconds, started_ms).await;
            let _ = this.update(cx, |this, cx| {
                match facts.map(|facts| decide(session.clone(), &facts)) {
                    Ok(Some(prompt)) => {
                        this.short_recordings
                            .prompts
                            .retain(|pending| pending.session != session);
                        this.short_recordings.prompts.push_back(prompt);
                        cx.notify();
                    }
                    Ok(None) => this.keep_capture(session, cx),
                    Err(error) => {
                        tracing::warn!(%error, "short recording check failed; keeping it");
                        this.keep_capture(session, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// The summary and "After the meeting ends" automations that waited for the check.
    fn keep_capture(&mut self, session: SessionId, cx: &mut Context<Self>) {
        Uploads::global(cx).update(cx, |uploads, cx| {
            uploads.capture_transcribed(session.clone(), cx)
        });
        self.run_automations(
            super::automation_runner::Trigger::MeetingCompleted,
            session,
            cx,
        );
    }

    pub(crate) fn short_recording_open(&self) -> bool {
        self.short_recordings.current().is_some()
    }

    /// "Delete" (`true`), or "Keep", Escape and a click outside (`false`).
    pub(crate) fn answer_short_recording(&mut self, delete: bool, cx: &mut Context<Self>) {
        let Some(prompt) = self.short_recordings.prompts.pop_front() else {
            return;
        };
        // A recording resumed in the same note meanwhile is not deleted under the user.
        if delete && !self.recording.contains(&prompt.session) {
            self.delete_notes(&[prompt.session], false, cx);
        } else {
            self.keep_capture(prompt.session, cx);
        }
        cx.notify();
    }

    pub(super) fn short_recording_dialog(
        &self,
        prompt: &Prompt,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use super::resource_list::{dialog_button, glass_dialog};
        let colors = theme(window);
        let title = crate::i18n::t_resolved("Keep this short recording?", cx);
        let text = description(prompt, crate::i18n::current_locale(cx));
        let keep = crate::i18n::t_resolved("Keep", cx);
        let delete = crate::i18n::t_resolved("Delete", cx);
        crate::i18n::locale_scope(
            "short-recording-locale",
            title.locale,
            glass_dialog(colors)
                .a11y_dialog(title.text)
                .on_mouse_down_out(
                    cx.listener(|this, _, _, cx| this.answer_short_recording(false, cx)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .text_center()
                        .text_size(px(13.))
                        .child(
                            div()
                                .line_height(px(20.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(title.text),
                        )
                        .child(
                            div()
                                .id("short-recording-description")
                                .a11y_text(text.clone())
                                .w_full()
                                .line_height(px(17.7))
                                .child(text),
                        ),
                )
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap_2()
                        .child(
                            dialog_button("dialog-cancel", keep.text, false, colors)
                                .a11y_language(keep.locale)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.answer_short_recording(false, cx)
                                })),
                        )
                        .child(
                            dialog_button("dialog-confirm", delete.text, true, colors)
                                .a11y_language(delete.locale)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.answer_short_recording(true, cx)
                                })),
                        ),
                ),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionId {
        SessionId("s".into())
    }

    fn facts(seconds: Option<u64>, words: usize) -> Facts {
        Facts {
            seconds,
            words,
            ..Facts::default()
        }
    }

    #[test]
    fn short_or_nearly_silent_new_recordings_ask_before_they_are_kept() {
        assert!(decide(session(), &facts(Some(30), 500)).is_some());
        assert!(decide(session(), &facts(Some(900), 9)).is_some());
        assert!(decide(session(), &facts(None, 9)).is_some());
        assert_eq!(decide(session(), &facts(Some(31), 10)), None);
        assert_eq!(decide(session(), &facts(None, 500)), None);
        // A resumed note already held a recording: its short addition is never offered.
        let resumed = Facts {
            earlier: true,
            ..facts(Some(5), 0)
        };
        assert_eq!(decide(session(), &resumed), None);
    }

    #[test]
    fn words_and_notes_are_read_from_stored_json() {
        let first = r#"[{"text":"hello"},{"text":" there friend"},{"text":""}]"#;
        let second = r#"[{"text":"bye"}]"#;
        assert_eq!(count_words([first, second, "not json"]), 4);

        assert!(!memo_has_content(""));
        assert!(!memo_has_content(
            r#"{"type":"doc","content":[{"type":"paragraph"},{"type":"paragraph","content":[{"type":"text","text":"  "}]}]}"#
        ));
        assert!(memo_has_content(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Agenda"}]}]}"#
        ));
        assert!(memo_has_content(
            r#"{"type":"doc","content":[{"type":"image","attrs":{"src":"a.png"}}]}"#
        ));
    }
}
