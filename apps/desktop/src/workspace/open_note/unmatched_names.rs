use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, Window, div, prelude::*,
    px,
};

use super::{NoteView, SessionMode, Theme, Uploads, current_tab};
use crate::{
    i18n,
    ui::{
        a11y::{Accessible, is_window_input_blocked},
        components::{Button, ButtonVariant},
    },
    workspace::resource_list as list,
};

pub(super) struct UnmatchedNamesDialog {
    focus: FocusHandle,
    keep: FocusHandle,
    replace: FocusHandle,
    return_focus: Option<FocusHandle>,
}

impl NoteView {
    pub(super) fn asks_about_names(&self, cx: &mut gpui::App) -> bool {
        self.session_id().is_some_and(|session| {
            Uploads::global(cx)
                .read(cx)
                .unmatched_names(session)
                .is_some()
        })
    }

    pub(crate) fn ignores_held_escape(&mut self, event: &KeyDownEvent) -> bool {
        self.names_escape &= event.is_held && event.keystroke.key == "escape";
        self.names_escape
    }

    pub(super) fn keep_names_question_focused(&self, window: &mut Window, cx: &mut gpui::App) {
        let tabs = self.tabs();
        let tab = current_tab(self.view.as_ref(), self.mode == SessionMode::Active, &tabs);
        if let Some(dialog) = &self.unmatched_names
            && let Some(editor) = self.shown_editor(&tab)
            && editor.focus_handle(cx).is_focused(window)
        {
            dialog.focus.focus(window, cx);
        }
    }

    pub(super) fn sync_unmatched_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asking = self.asks_about_names(cx);
        if asking && self.unmatched_names.is_none() {
            let title = self.title.read(cx);
            if title.buffer.marked.is_some() && title.focus_handle(cx).is_focused(window) {
                return;
            }
            let dialog = UnmatchedNamesDialog {
                focus: cx.focus_handle(),
                keep: cx.focus_handle(),
                replace: cx.focus_handle(),
                return_focus: window.focused(cx),
            };
            dialog.focus.focus(window, cx);
            self.unmatched_names = Some(dialog);
        } else if asking
            && let Some(dialog) = &self.unmatched_names
            && !dialog.focus.is_rendered(window)
        {
            dialog.focus.focus(window, cx);
        } else if !asking
            && let Some(dialog) = self.unmatched_names.take()
            && dialog.focus.contains_focused(window, cx)
            && let Some(focus) = dialog.return_focus
        {
            focus.focus(window, cx);
        }
    }

    fn keep_original_transcript(&mut self, window: &Window, cx: &mut Context<Self>) {
        if is_window_input_blocked(window, cx) {
            return;
        }
        if let Some(session) = self.session_id().cloned() {
            let runtime = self.runtime.clone();
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.keep_original(&runtime, &session, cx)
            });
        }
    }

    fn replace_original_transcript(&mut self, window: &Window, cx: &mut Context<Self>) {
        if is_window_input_blocked(window, cx) {
            return;
        }
        if let Some(session) = self.session_id().cloned() {
            let runtime = self.runtime.clone();
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.replace_original(&runtime, session, cx)
            });
        }
    }

    fn unmatched_names_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = &self.unmatched_names else {
            return;
        };
        match event.keystroke.key.as_str() {
            "escape" => {
                self.names_escape = true;
                self.keep_original_transcript(window, cx)
            }
            "tab" => {
                let next = if dialog.keep.is_focused(window)
                    || (event.keystroke.modifiers.shift && !dialog.replace.is_focused(window))
                {
                    &dialog.replace
                } else {
                    &dialog.keep
                };
                next.focus(window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn unmatched_names_dialog(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.unmatched_names.as_ref()?;
        let people = Uploads::global(cx)
            .read(cx)
            .unmatched_names(self.session_id()?)?;
        let names: Vec<String> = people
            .iter()
            .map(|person| match (&person.name, person.is_self) {
                (Some(name), true) => i18n::tf("{name} (you)", &[("name", name)], cx),
                (Some(name), false) => name.clone(),
                (None, true) => i18n::t("You", cx).to_owned(),
                (None, false) => i18n::t("Unnamed", cx).to_owned(),
            })
            .collect();
        let title = i18n::t_resolved("Replace the original transcript?", cx);
        let reason = i18n::t(
            if names.is_empty() {
                "The new transcript is ready, but some names you added can't be matched to it."
            } else {
                "The new transcript is ready, but it isn't clear where these people speak:"
            },
            cx,
        );
        let outcome = i18n::t(
            "If you replace the original, you'll need to add these names again. The other names you added stay.",
            cx,
        );
        let text = |id: &'static str, text: &'static str| {
            div()
                .id(id)
                .a11y_text(text)
                .w_full()
                .text_center()
                .line_height(px(17.7))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        let view = list::glass_dialog(colors)
            .a11y_dialog(title.text)
            .debug_selector(|| "unmatched-names".into())
            .max_h(window.viewport_size().height - px(32.))
            .text_size(px(13.))
            .text_color(colors.foreground)
            .track_focus(&dialog.focus)
            .on_key_down(cx.listener(Self::unmatched_names_key))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .gap_2()
                    .child(
                        div()
                            .text_center()
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(title.text),
                    )
                    .child(text("unmatched-names-reason", reason))
                    .when(!names.is_empty(), |view| {
                        view.child(
                            div()
                                .id("unmatched-names-list")
                                .a11y_group(gpui::Role::List, reason)
                                .min_h_0()
                                .overflow_y_scroll()
                                .children(names.into_iter().enumerate().map(|(index, name)| {
                                    div()
                                        .id(("unmatched-name", index))
                                        .role(gpui::Role::ListItem)
                                        .aria_label(name.clone())
                                        .text_center()
                                        .line_height(px(20.))
                                        .child(name)
                                })),
                        )
                    })
                    .child(text("unmatched-names-outcome", outcome)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap_2()
                    .child(
                        Button::new("unmatched-names-keep", ButtonVariant::Primary, &colors)
                            .label(i18n::t("Keep original", cx))
                            .track_focus(&dialog.keep)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.keep_original_transcript(window, cx)
                            })),
                    )
                    .child(
                        Button::new("unmatched-names-replace", ButtonVariant::Outline, &colors)
                            .label(i18n::t("Replace original", cx))
                            .track_focus(&dialog.replace)
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                if event.click_count() == 1 {
                                    this.replace_original_transcript(window, cx)
                                }
                            })),
                    ),
            );
        Some(list::modal(
            window,
            i18n::locale_scope("unmatched-names-locale", title.locale, view).into_any_element(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError, SessionId};
    use gpui::Role;
    use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        meeting::{
            MeetingServices, capture::CaptureService, playback::Playback,
            retention::session_directory, store::*, upload::*,
        },
        product::local::{data, export},
        test_support::block_until,
        ui::a11y::TestA11yWindow,
    };

    const TITLE: &str = "Replace the original transcript?";
    const REMOTE: usize = 1;

    type Said = (&'static str, f64, usize, Option<usize>);

    const ORIGINAL: &[Said] = &[
        ("welcome", 0., 0, None),
        ("hello", 2., REMOTE, Some(0)),
        ("everyone", 2.5, REMOTE, Some(0)),
        ("good", 5., REMOTE, Some(1)),
        ("morning", 5.5, REMOTE, Some(1)),
        ("lets", 8., REMOTE, Some(0)),
        ("start", 8.5, REMOTE, Some(0)),
    ];

    struct Recording {
        window: TestA11yWindow<NoteView>,
        runtime: RuntimeHandle,
        session: SessionId,
        heard: Arc<Mutex<Vec<Said>>>,
        sent: Arc<AtomicUsize>,
        directory: tempfile::TempDir,
    }

    impl Recording {
        fn new(names: &[Value]) -> Self {
            struct Vault(PathBuf);
            impl anlg_storage::StorageRuntime for Vault {
                fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
                    Ok(self.0.clone())
                }
                fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
                    Ok(self.0.clone())
                }
            }
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let session =
                futures::executor::block_on(runtime.create_note("Sync".into()).unwrap().receive())
                    .unwrap()
                    .summary
                    .id;
            let audio = session_directory(directory.path(), &session).unwrap();
            std::fs::create_dir_all(&audio).unwrap();
            std::fs::write(audio.join("audio.mp3"), b"synthetic").unwrap();

            let heard = Arc::new(Mutex::new(ORIGINAL.to_vec()));
            let sent = Arc::new(AtomicUsize::new(0));
            let transcriber: Transcriber = {
                let (heard, sent) = (heard.clone(), sent.clone());
                Arc::new(move |_, _, _, _, _| {
                    sent.fetch_add(1, Ordering::SeqCst);
                    let response = response(&heard.lock().unwrap());
                    Box::pin(async move {
                        Ok(Transcription {
                            response,
                            provider: "deepgram".into(),
                            model: "synthetic".into(),
                            coverage: None,
                        })
                    })
                })
            };
            let capture = CaptureService::spawn(
                runtime.clone(),
                Arc::new(anlg_audio_mock::MockAudio::new(1)),
                Arc::new(Vault(directory.path().into())),
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            )
            .unwrap();
            let vault = directory.path().to_path_buf();
            let view_runtime = runtime.clone();
            let window = TestA11yWindow::open(
                gpui::size(px(800.), px(600.)),
                move |cx| {
                    cx.set_global(i18n::LocaleState::new("en"));
                    cx.set_global(MeetingServices {
                        capture,
                        playback: Playback::spawn().unwrap(),
                        vault,
                    });
                    cx.set_global(TranscriberGlobal(transcriber));
                },
                move |window, cx| NoteView::new(view_runtime, window, cx),
            );
            let recording = Self {
                window,
                runtime,
                session,
                heard,
                sent,
                directory,
            };
            recording.sql(
                "INSERT INTO humans (id, name) VALUES ('ana', 'Ana Lima'), ('ben', 'Ben Ortiz')",
                vec![],
            );
            recording.store("old", names);
            let session = recording.session.clone();
            recording
                .window
                .update_view(|note, _, cx| note.open(session, cx));
            block_until("the note", || {
                recording.window.draw_tree();
                recording.window.update_view(|note, _, _| {
                    note.current.is_some() && !note.load_phase.is_opening()
                })
            });
            recording
        }

        fn sql(&self, sql: &'static str, params: Vec<Value>) -> Vec<Value> {
            futures::executor::block_on(
                self.runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), params)
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        }

        fn store(&self, id: &str, names: &[Value]) {
            let words: Vec<_> = ORIGINAL
                .iter()
                .enumerate()
                .map(|(index, (text, start, channel, _))| {
                    json!({
                        "id": format!("{id}{index}"), "text": format!(" {text}"), "channel": channel,
                        "start_ms": (start * 1000.) as i64, "end_ms": (start * 1000.) as i64 + 400,
                    })
                })
                .collect();
            let hint = |id: String, word: usize, kind: &str, value: &Value| json!({"id": id, "word_id": format!("old{word}"), "type": kind, "value": value.to_string()});
            let numbers = ORIGINAL.iter().enumerate().filter_map(|(index, said)| {
                let value = json!({"channel": said.2, "speaker_index": said.3?});
                Some(hint(
                    format!("n{index}"),
                    index,
                    "provider_speaker_index",
                    &value,
                ))
            });
            let names = names
                .iter()
                .enumerate()
                .map(|(index, name)| hint(format!("u{index}"), 1, "user_speaker_assignment", name));
            let hints: Vec<_> = numbers.chain(names).collect();
            self.sql(
                "INSERT INTO transcripts (id, session_id, started_at_ms, words_json, speaker_hints_json) VALUES (?, ?, 0, ?, ?)",
                vec![json!(id), json!(self.session), json!(json!(words).to_string()), json!(json!(hints).to_string())],
            );
        }

        fn hears(&self, said: impl Fn(&Said) -> Option<Said>) {
            *self.heard.lock().unwrap() = ORIGINAL.iter().filter_map(said).collect();
        }

        fn retranscribe(&self) {
            let (runtime, session) = (self.runtime.clone(), self.session.clone());
            self.window.update_view(|_, _, cx| {
                Uploads::global(cx).update(cx, |uploads, cx| {
                    uploads.retranscribe(&runtime, session, cx)
                })
            });
        }

        fn edit(&self, text: &str) {
            let edited = TranscriptStore(self.runtime.clone()).edit_segment_text(
                "old".into(),
                vec!["old1".into()],
                text.into(),
                [("old1".into(), "hello".into())].into(),
                None,
            );
            futures::executor::block_on(edited.unwrap().receive()).unwrap();
        }

        fn name(&self, person: &str, word: usize) {
            let (_, _, channel, speaker) = ORIGINAL[word];
            let named = TranscriptStore(self.runtime.clone()).assign(SpeakerAssignment {
                transcript_id: "old".into(),
                anchor: format!("old{word}"),
                human_id: person.into(),
                scope: SpeakerScope::All {
                    channel: channel as i32,
                    speaker_index: speaker.unwrap() as i32,
                },
            });
            futures::executor::block_on(named.unwrap().receive()).unwrap();
        }

        fn hold_answers(&self) -> Arc<tokio::sync::Semaphore> {
            let answers = Arc::new(tokio::sync::Semaphore::new(0));
            let (heard, sent, held) = (self.heard.clone(), self.sent.clone(), answers.clone());
            let transcriber: Transcriber = Arc::new(move |_, _, _, _, cancellation| {
                sent.fetch_add(1, Ordering::SeqCst);
                let response = response(&heard.lock().unwrap());
                let held = held.clone();
                Box::pin(async move {
                    tokio::select! {
                        _ = cancellation.cancelled() => return Err(ServiceError::Cancelled),
                        answer = held.acquire() => answer.unwrap().forget(),
                    }
                    Ok(Transcription {
                        response,
                        provider: "deepgram".into(),
                        model: "synthetic".into(),
                        coverage: None,
                    })
                })
            });
            self.window
                .update_view(|_, _, cx| cx.set_global(TranscriberGlobal(transcriber)));
            answers
        }

        fn retry(&self) {
            self.window.update_view(|_, _, cx| {
                Uploads::global(cx).update(cx, |uploads, cx| {
                    uploads.retry(&self.runtime, self.session.clone(), cx)
                })
            });
        }

        fn retrying(&self) -> bool {
            self.window
                .update_view(|_, _, cx| Uploads::global(cx).read(cx).retrying(&self.session))
        }

        fn offer(&self, audio: Value, capture_pending: bool) {
            self.sql(
                "INSERT INTO app_settings (id, value_json) VALUES ('capture_retry:' || ?, ?)",
                vec![json!(self.session), json!(audio.to_string())],
            );
            if capture_pending {
                self.sql(
                    "INSERT INTO app_settings (id, value_json) VALUES ('capture_lifecycle_pending:' || ?, '{}')",
                    vec![json!(self.session)],
                );
            }
        }

        fn offered(&self) -> bool {
            futures::executor::block_on(crate::meeting::resend::waiting(
                &self.runtime,
                &self.session,
            ))
            .unwrap()
        }

        fn failed(&self) -> bool {
            self.window.draw_tree();
            self.window.update_view(|_, _, cx| {
                matches!(
                    Uploads::global(cx).read(cx).job(&self.session),
                    Some(Job::Failed(_))
                )
            })
        }

        fn click_replace(&self, click_count: usize) {
            let tree = self.window.draw_tree();
            let button = tree.find(Role::Button, "Replace original");
            let bounds = button.raw().bounds().unwrap();
            self.window.update_view(|_, window, cx| {
                let scale = window.scale_factor();
                let position = gpui::point(
                    px((bounds.x0 + bounds.x1) as f32 / 2. / scale),
                    px((bounds.y0 + bounds.y1) as f32 / 2. / scale),
                );
                cx.spawn_in(window, async move |_, cx| {
                    let _ = cx.update(|window, cx| {
                        window.dispatch_event(
                            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                position,
                                click_count,
                                ..Default::default()
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                position,
                                click_count,
                                ..Default::default()
                            }),
                            cx,
                        );
                    });
                })
                .detach();
            });
        }

        fn replace_twice(&self) {
            self.window.update_view(|_, _, cx| {
                Uploads::global(cx).update(cx, |uploads, cx| {
                    for _ in 0..2 {
                        uploads.replace_original(&self.runtime, self.session.clone(), cx);
                    }
                })
            });
            block_until("the decision", || {
                self.window.draw_tree();
                !self
                    .window
                    .update_view(|_, _, cx| Uploads::global(cx).read(cx).running(&self.session))
            });
        }

        fn saved(&self) -> bool {
            self.window.draw_tree();
            let running = self
                .window
                .update_view(|_, _, cx| Uploads::global(cx).read(cx).running(&self.session));
            !running && self.transcripts().iter().all(|row| row["id"] != "old")
        }

        fn asks(&self) -> bool {
            self.window
                .draw_tree()
                .try_find(Role::Dialog, TITLE)
                .is_some()
        }

        fn press(&self, button: &str) {
            let tree = self.window.draw_tree();
            self.window.press(tree.find(Role::Button, button).id);
        }

        fn key(&self, key: &'static str) {
            let window: gpui::AnyWindowHandle = self.window.window.into();
            self.window.app.update(|cx| {
                window
                    .update(cx, |_, window, cx| {
                        window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx)
                    })
                    .unwrap()
            });
            self.window.draw_tree();
        }

        fn transcripts(&self) -> Vec<Value> {
            self.sql(
                "SELECT id, words_json, speaker_hints_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY id",
                vec![json!(self.session)],
            )
        }

        fn sent(&self) -> usize {
            self.sent.load(Ordering::SeqCst)
        }

        fn shown(&self) -> Vec<(String, String)> {
            let loaded = futures::executor::block_on(
                TranscriptStore(self.runtime.clone())
                    .load(self.session.clone(), CancellationToken::new())
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            loaded
                .segments
                .iter()
                .map(|segment| {
                    (
                        segment.speaker_label.clone(),
                        segment.text.trim().to_owned(),
                    )
                })
                .collect()
        }

        fn close(self) {
            futures::executor::block_on(self.runtime.shutdown()).unwrap();
        }
    }

    fn response(said: &[Said]) -> Response {
        let channel = |channel: usize| {
            let words: Vec<_> = said
                .iter()
                .filter(|said| said.2 == channel)
                .map(|(text, start, _, speaker)| Word {
                    word: (*text).into(),
                    start: *start,
                    end: start + 0.4,
                    confidence: 1.,
                    channel: channel as i32,
                    speaker: *speaker,
                    punctuated_word: Some((*text).into()),
                })
                .collect();
            Channel {
                alternatives: vec![Alternatives {
                    transcript: words
                        .iter()
                        .map(|word| word.word.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                    confidence: 1.,
                    words,
                }],
            }
        };
        Response {
            metadata: json!({}),
            results: Results {
                channels: vec![channel(0), channel(1)],
            },
        }
    }

    fn voice(human: &str, speaker: usize) -> Value {
        json!({"human_id": human, "scope": "speaker", "channel": REMOTE, "speaker_index": speaker})
    }

    fn turn(human: &str, words: &[&str]) -> Value {
        json!({"human_id": human, "scope": "segment", "word_ids": words})
    }

    fn lines(lines: &[(&str, &str)]) -> Vec<(String, String)> {
        lines
            .iter()
            .map(|(name, text)| ((*name).into(), (*text).into()))
            .collect()
    }

    fn without_ben(said: &Said) -> Option<Said> {
        (said.3 != Some(1)).then_some(*said)
    }

    #[test]
    fn retranscribing_keeps_names_in_the_transcript_ai_context_and_export() {
        for (names, expected) in [
            (
                vec![voice("ana", 0), voice("ben", 1)],
                lines(&[
                    ("You", "welcome"),
                    ("Ana Lima", "hello everyone"),
                    ("Ben Ortiz", "good morning"),
                    ("Ana Lima", "lets start"),
                ]),
            ),
            (
                vec![turn("ana", &["old1", "old2"])],
                lines(&[
                    ("You", "welcome"),
                    ("Ana Lima", "hello everyone"),
                    ("Speaker 1", "good morning"),
                    ("Speaker 2", "lets start"),
                ]),
            ),
        ] {
            let recording = Recording::new(&names);
            recording.hears(|(text, start, channel, speaker)| {
                Some((*text, *start, *channel, speaker.map(|speaker| 1 - speaker)))
            });
            recording.retranscribe();
            block_until("the new transcript", || recording.saved());

            assert!(!recording.asks());
            let rows = recording.transcripts();
            assert_eq!(rows.len(), 1);
            assert_ne!(rows[0]["id"], "old");
            assert_eq!(recording.shown(), expected);

            let context = futures::executor::block_on(crate::meeting::context::load(
                &recording.runtime,
                recording.session.clone(),
            ))
            .unwrap();
            let crate::meeting::ai::Part::Text { text: context } = &context.history[0].parts[0]
            else {
                panic!("the context is text");
            };
            let meeting = futures::executor::block_on(data::snapshot(
                &recording.runtime,
                recording.session.clone(),
            ))
            .unwrap();
            let path = recording.directory.path().join("export.md");
            let options = export::ExportOptions {
                format: export::Format::Markdown,
                summary: false,
                transcript: true,
                ..Default::default()
            };
            export::export(&meeting, &options, &path).unwrap();
            let exported = std::fs::read_to_string(path).unwrap();
            for name in ["Ana Lima", "Ben Ortiz"] {
                let named = expected.iter().any(|(label, _)| label == name);
                assert_eq!(context.contains(name), named, "{context}");
                assert_eq!(exported.contains(name), named, "{exported}");
            }
            recording.close();
        }
    }

    #[test]
    fn a_name_without_a_match_keeps_the_original_until_the_person_decides() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let original = recording.transcripts();
        recording.hears(without_ben);
        recording.retranscribe();
        block_until("the question", || recording.asks());
        assert_eq!(recording.transcripts(), original);
        assert!(!recording.saved());
        let tree = recording.window.draw_tree();
        assert!(tree.try_find(Role::ListItem, "Ben Ortiz").is_some());
        assert!(tree.try_find(Role::ListItem, "Ana Lima").is_none());

        recording.retranscribe();
        for key in ["space", "enter"] {
            recording.key(key);
            assert!(recording.asks(), "{key} must not decide on its own");
        }
        recording.key("tab");
        assert_eq!(
            recording.window.draw_tree().focused().label(),
            "Keep original"
        );
        recording.key("tab");
        assert_eq!(
            recording.window.draw_tree().focused().label(),
            "Replace original"
        );
        recording.key("tab");
        assert_eq!(
            recording.window.draw_tree().focused().label(),
            "Keep original"
        );
        recording.key("escape");
        assert!(!recording.asks());
        assert_eq!(recording.transcripts(), original);
        assert_eq!(recording.sent(), 1);

        recording.retranscribe();
        block_until("the question again", || recording.asks());
        assert_eq!(recording.sent(), 2);
        recording.press("Replace original");
        block_until("the new transcript", || recording.saved());
        assert!(!recording.asks());
        assert_eq!(
            recording.sent(),
            2,
            "deciding must not send the audio again"
        );
        assert_eq!(
            recording.shown(),
            lines(&[
                ("You", "welcome"),
                ("Ana Lima", "hello everyone lets start")
            ])
        );
        recording.close();
    }

    #[test]
    fn a_transcript_changed_while_the_question_is_open_is_not_overwritten_unchecked() {
        let recording = Recording::new(&[voice("ben", 1)]);
        recording.hears(without_ben);
        recording.retranscribe();
        block_until("the question", || recording.asks());

        recording.sql(
            "UPDATE transcripts SET speaker_hints_json = replace(speaker_hints_json, 'ben', 'ana') WHERE id = 'old' AND ?",
            vec![json!(1)],
        );
        let renamed = recording.transcripts();
        recording.press("Replace original");
        block_until("the question about the new name", || {
            recording
                .window
                .draw_tree()
                .try_find(Role::ListItem, "Ana Lima")
                .is_some()
        });
        assert_eq!(recording.transcripts(), renamed);

        recording.store("added", &[]);
        let grown = recording.transcripts();
        assert_eq!(grown.len(), 2);
        recording.press("Replace original");
        block_until("the refusal", || {
            recording.window.draw_tree();
            recording.window.update_view(|_, _, cx| {
                matches!(
                    Uploads::global(cx).read(cx).job(&recording.session),
                    Some(Job::Failed(_))
                )
            })
        });
        assert!(!recording.asks());
        assert!(!recording.saved());
        assert_eq!(recording.transcripts(), grown);
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn replacing_never_overwrites_words_edited_while_the_question_is_open() {
        for unnamed in [false, true] {
            let recording = Recording::new(&[turn("ben", &["old3", "old4"])]);
            recording.hears(without_ben);
            recording.retranscribe();
            block_until("the question", || recording.asks());

            recording.edit("howdy");
            if unnamed {
                recording.sql(
                    "UPDATE transcripts SET speaker_hints_json = json_remove(speaker_hints_json, '$[#-1]') WHERE id = 'old' AND ?",
                    vec![json!(1)],
                );
            }
            let edited = recording.transcripts();
            recording.replace_twice();
            assert_eq!(recording.transcripts(), edited);
            assert!(!recording.asks());
            assert_eq!(recording.sent(), 1);
            recording.close();
        }
    }

    #[test]
    fn saving_a_line_unchanged_while_the_question_is_open_does_not_ask_again() {
        let recording = Recording::new(&[voice("ben", 1)]);
        recording.hears(without_ben);
        recording.retranscribe();
        block_until("the question", || recording.asks());

        recording.edit("hello");
        recording.replace_twice();
        assert!(recording.saved());
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn replacing_never_overwrites_a_change_the_app_cannot_read() {
        let recording = Recording::new(&[voice("ana", 0)]);
        recording.sql(
            "UPDATE transcripts SET words_json = json_insert(words_json, '$[#]', json(?)) WHERE id = 'old'",
            vec![json!(r#"{"id":"odd","text":7}"#)],
        );
        recording.retranscribe();
        block_until("the question", || recording.asks());

        recording.sql(
            "UPDATE transcripts SET words_json = json_replace(words_json, '$[#-1].text', ?) WHERE id = 'old'",
            vec![json!(8)],
        );
        let changed = recording.transcripts();
        recording.replace_twice();
        assert_eq!(recording.transcripts(), changed);
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn a_double_click_never_answers_a_question_that_just_changed() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.hears(without_ben);
        recording.retranscribe();
        block_until("the question", || recording.asks());

        recording.name("ben", 1);
        let renamed = recording.transcripts();
        for click_count in [1, 2] {
            recording.click_replace(click_count);
            block_until("the decision", || recording.asks());
        }
        assert_eq!(recording.transcripts(), renamed);
        recording.click_replace(1);
        block_until("the new transcript", || recording.saved());
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn a_new_transcript_never_overwrites_words_edited_while_it_was_made() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let answers = recording.hold_answers();
        for text in ["howdy", "howdy partner"] {
            let sent = recording.sent();
            recording.retranscribe();
            block_until("the send", || {
                recording.window.draw_tree();
                recording.sent() > sent
            });
            recording.edit(text);
            let edited = recording.transcripts();
            answers.add_permits(1);
            block_until("the refusal", || recording.failed());
            assert_eq!(recording.transcripts(), edited);
            assert!(!recording.asks());
            assert_eq!(recording.sent(), sent + 1);
        }
        recording.close();
    }

    #[test]
    fn retry_keeps_names_and_words_edited_after_it_was_pressed() {
        for case in ["matched", "unmatched", "edited", "named"] {
            let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
            recording.sql(
                "INSERT INTO humans (id, name) VALUES ('cleo', 'Cleo Park')",
                vec![],
            );
            let answers = recording.hold_answers();
            if case == "unmatched" {
                recording.hears(without_ben);
            }
            recording.offer(json!(["saved"]), false);
            recording.retry();
            if case == "edited" {
                recording.edit("howdy");
            }
            block_until("the send", || {
                recording.window.draw_tree();
                recording.sent() == 1
            });
            if case == "named" {
                recording.name("cleo", 1);
            }
            let before = recording.transcripts();
            answers.add_permits(1);
            block_until("the answer", || {
                recording.saved() || recording.asks() || recording.failed()
            });
            let kept = recording.transcripts() == before;
            assert_eq!(kept, matches!(case, "unmatched" | "edited"), "{case}");
            assert_eq!(recording.asks(), case == "unmatched", "{case}");
            assert!(!recording.offered(), "{case}");
            assert_eq!(recording.sent(), 1, "{case}");
            if matches!(case, "matched" | "named") {
                let person = if case == "named" {
                    "Cleo Park"
                } else {
                    "Ana Lima"
                };
                assert_eq!(recording.shown()[1].0, person);
                assert_eq!(recording.shown()[2].0, "Ben Ortiz");
            }
            recording.close();
        }
    }

    #[test]
    fn retry_is_offered_again_unsent_if_it_cant_read_the_original() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.offer(json!(["saved"]), false);
        recording.sql(
            "ALTER TABLE transcript_live_deltas RENAME TO moved_deltas",
            vec![],
        );
        recording.retry();
        block_until("the offer", || {
            recording.window.draw_tree();
            recording.offered() && !recording.retrying()
        });
        assert_eq!(recording.sent(), 0);
        recording.sql(
            "ALTER TABLE moved_deltas RENAME TO transcript_live_deltas",
            vec![],
        );
        recording.retry();
        block_until("the save", || recording.saved());
        assert_eq!(recording.sent(), 1);
        assert!(!recording.offered());
        recording.close();
    }

    #[test]
    fn keeping_the_original_ends_only_the_answered_retry() {
        for (audio, capture_pending, offered) in [
            (json!(["saved"]), false, false),
            (json!(["saved", "live:part"]), false, false),
            (json!(["saved", "live:part"]), true, true),
            (json!(["live:part"]), true, true),
        ] {
            let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
            recording.hears(without_ben);
            recording.offer(audio, capture_pending);
            recording.retranscribe();
            block_until("the question", || recording.asks());
            assert!(recording.offered());
            recording.press("Keep original");
            assert_eq!(recording.offered(), offered);
            assert_eq!(recording.sent(), 1);
            recording.close();
        }
    }

    #[test]
    fn keeping_the_original_ends_a_retry_that_could_not_read_it_at_first() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.hears(without_ben);
        recording.offer(json!(["saved", "live:part"]), false);
        recording.sql(
            "ALTER TABLE transcript_live_deltas RENAME TO moved_deltas",
            vec![],
        );
        recording.retry();
        block_until("the offer", || {
            recording.window.draw_tree();
            recording.offered() && !recording.retrying()
        });
        recording.sql(
            "ALTER TABLE moved_deltas RENAME TO transcript_live_deltas",
            vec![],
        );
        recording.retranscribe();
        block_until("the question", || recording.asks());
        recording.press("Keep original");
        assert!(!recording.offered());
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn a_kept_name_can_be_changed_for_the_whole_voice_afterwards() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.sql(
            "INSERT INTO humans (id, name) VALUES ('cleo', 'Cleo Park')",
            vec![],
        );
        {
            let mut heard = recording.heard.lock().unwrap();
            heard.insert(5, ("wait", 6.6, REMOTE, Some(0)));
        }
        recording.retranscribe();
        block_until("the save", || recording.saved());
        let transcript = &recording.transcripts()[0];
        let words: Vec<Value> =
            serde_json::from_str(transcript["words_json"].as_str().unwrap()).unwrap();
        let anchor = words
            .iter()
            .find(|word| word["text"].as_str().unwrap().trim() == "hello")
            .unwrap();
        let named = TranscriptStore(recording.runtime.clone()).assign(SpeakerAssignment {
            transcript_id: transcript["id"].as_str().unwrap().into(),
            anchor: anchor["id"].as_str().unwrap().into(),
            human_id: "cleo".into(),
            scope: SpeakerScope::All {
                channel: REMOTE as i32,
                speaker_index: 0,
            },
        });
        futures::executor::block_on(named.unwrap().receive()).unwrap();
        let shown = recording.shown();
        let shown: Vec<_> = shown
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("You", "welcome"),
                ("Cleo Park", "hello everyone"),
                ("Ben Ortiz", "good morning"),
                ("Cleo Park", "wait lets start"),
            ]
        );
        recording.close();
    }

    #[test]
    fn keeping_the_original_never_ends_a_retry_for_audio_still_waiting() {
        use crate::meeting::resend;

        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.hears(without_ben);
        recording.offer(json!(["saved", "live:part"]), true);
        recording.sql(
            "INSERT INTO app_settings (id, value_json) VALUES ('capture_retry:other', '[\"saved\"]')",
            vec![],
        );
        recording.sql(
            "ALTER TABLE transcript_live_deltas RENAME TO moved_deltas",
            vec![],
        );
        recording.retry();
        block_until("the retry", || {
            recording.window.draw_tree();
            !recording.retrying()
        });
        recording.sql(
            "ALTER TABLE moved_deltas RENAME TO transcript_live_deltas",
            vec![],
        );
        recording.retranscribe();
        block_until("the question", || recording.asks());
        recording.press("Keep original");
        assert!(!recording.asks());
        assert_eq!(recording.sent(), 1);
        resend::forget(&recording.session);
        assert!(recording.offered());
        let waiting = recording.sql(
            "SELECT id FROM app_settings WHERE id = 'capture_retry:other' OR id = 'capture_lifecycle_pending:' || ?",
            vec![json!(recording.session)],
        );
        assert_eq!(waiting.len(), 2);
        recording.close();
    }

    #[test]
    fn a_note_deleted_while_its_answer_is_saved_still_offers_retry_after_undo() {
        use crate::{meeting::resend, workspace::undo_delete};

        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let original = recording.transcripts();
        let answers = recording.hold_answers();
        recording.offer(json!(["saved"]), false);
        recording.retry();
        block_until("the send", || {
            recording.window.draw_tree();
            recording.sent() == 1
        });
        let tombstone: Arc<str> = "2026-01-01T00:00:00.000Z".into();
        resend::retry_interrupted(&recording.session);
        resend::hold(&recording.runtime, &recording.session);
        let session = recording.session.clone();
        let deleted = undo_delete::soft_delete(&recording.runtime, session, tombstone.clone());
        futures::executor::block_on(deleted.unwrap().receive()).unwrap();
        answers.add_permits(1);
        block_until("the end of the job", || {
            recording.window.draw_tree();
            !recording
                .window
                .update_view(|_, _, cx| Uploads::global(cx).read(cx).running(&recording.session))
        });
        let session = recording.session.clone();
        let restored = undo_delete::restore(&recording.runtime, session, tombstone);
        futures::executor::block_on(restored.unwrap().receive()).unwrap();
        assert!(!recording.failed());
        assert!(recording.offered());
        assert_eq!(recording.transcripts(), original);
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn retry_waits_for_an_answer_to_the_open_question() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let original = recording.transcripts();
        recording.window.update_view(|_, _, cx| {
            crate::application::toasts::install(cx);
        });
        recording.hears(without_ben);
        recording.offer(json!(["saved"]), false);
        recording.retranscribe();
        block_until("the question", || recording.asks());
        recording.retry();
        assert!(!recording.retrying());
        assert!(recording.asks());
        assert!(recording.offered());
        let offer = retry_toast_id(&recording.session);
        block_until("the offer", || {
            recording.window.draw_tree();
            recording
                .window
                .update_view(|_, _, cx| crate::application::toasts::is_showing(&offer, cx))
        });
        recording.press("Keep original");
        assert!(!recording.offered());
        assert_eq!(recording.sent(), 1);
        assert_eq!(recording.transcripts(), original);
        recording.close();
    }

    #[test]
    fn retry_still_runs_when_one_place_is_left_in_the_work_queue() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.offer(json!(["saved"]), false);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let (started, running) = futures::channel::oneshot::channel();
        let hold = |started: Option<futures::channel::oneshot::Sender<()>>| {
            let release = release.clone();
            let held = recording.runtime.submit(move |_| async move {
                if let Some(started) = started {
                    started.send(()).unwrap();
                }
                release.acquire().await.unwrap().forget();
                Ok(())
            });
            held.unwrap()
        };
        let mut waiting = vec![hold(Some(started))];
        futures::executor::block_on(running).unwrap();
        waiting.extend((1..desktop_runtime::QUEUE_CAPACITY).map(|_| hold(None)));
        recording.retry();
        release.add_permits(waiting.len());
        for reply in waiting {
            futures::executor::block_on(reply.receive()).unwrap();
        }
        block_until("the new transcript", || recording.saved());
        assert_eq!(recording.sent(), 1);
        assert_eq!(recording.shown()[1].0, "Ana Lima");
        recording.close();
    }

    #[test]
    fn re_transcribe_sends_nothing_if_it_cant_read_the_original() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let (started, running) = futures::channel::oneshot::channel();
        let mut started = Some(started);
        let mut waiting = Vec::new();
        let mut hold = || {
            let (release, started) = (release.clone(), started.take());
            recording.runtime.submit(move |_| async move {
                if let Some(started) = started {
                    started.send(()).unwrap();
                }
                release.acquire().await.unwrap().forget();
                Ok(())
            })
        };
        waiting.push(hold().unwrap());
        futures::executor::block_on(running).unwrap();
        let full = loop {
            match hold() {
                Ok(reply) => waiting.push(reply),
                Err(error) => break error,
            }
        };
        assert!(matches!(full, ServiceError::Busy));
        recording.retranscribe();
        release.add_permits(waiting.len());
        for reply in waiting {
            futures::executor::block_on(reply.receive()).unwrap();
        }
        recording.edit("howdy");
        let edited = recording.transcripts();
        block_until("the refusal", || recording.failed() || recording.saved());
        assert_eq!(recording.transcripts(), edited);
        assert_eq!(recording.sent(), 0);
        recording.close();
    }

    #[test]
    fn undo_restarts_re_transcribe_against_the_words_from_when_it_was_pressed() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        let session = &recording.session;
        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.retranscribe(&recording.runtime, session.clone(), cx);
                uploads.abandon(std::slice::from_ref(session), cx);
            })
        });
        recording.edit("howdy");
        let edited = recording.transcripts();
        assert_eq!(recording.sent(), 0);
        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.resume(&recording.runtime, session, cx)
            })
        });
        block_until("the refusal", || recording.failed() || recording.saved());
        assert_eq!(recording.transcripts(), edited);
        assert!(recording.failed());
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn replacing_uses_names_changed_while_the_question_is_open() {
        let recording = Recording::new(&[voice("ana", 0), voice("ben", 1)]);
        recording.hears(without_ben);
        recording.retranscribe();
        block_until("the question", || recording.asks());

        recording.edit("hello");
        recording.name("ben", 1);
        let renamed = recording.transcripts();
        recording.replace_twice();
        assert_eq!(recording.transcripts(), renamed);
        assert!(recording.asks());

        recording.replace_twice();
        assert!(recording.saved());
        assert_eq!(
            recording.shown(),
            lines(&[
                ("You", "welcome"),
                ("Ben Ortiz", "hello everyone lets start")
            ])
        );
        assert_eq!(recording.sent(), 1);
        recording.close();
    }

    #[test]
    fn deleting_and_locking_the_note_never_answers_the_question() {
        let recording = Recording::new(&[voice("ben", 1)]);
        let original = recording.transcripts();
        let session = recording.session.clone();
        recording.hears(without_ben);
        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.retranscribe(&recording.runtime, session.clone(), cx);
                uploads.abandon(std::slice::from_ref(&session), cx);
                uploads.resume(&recording.runtime, &session, cx);
            })
        });
        block_until("the question after undo", || recording.asks());
        assert_eq!(recording.transcripts(), original);
        let sent = recording.sent();

        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.abandon(std::slice::from_ref(&session), cx);
                uploads.resume(&recording.runtime, &session, cx);
            });
            crate::application::lock::install_for_test(
                recording.runtime.clone(),
                [session.clone()].into(),
                cx,
            );
            cx.notify();
        });
        assert!(!recording.asks());
        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.replace_original(&recording.runtime, session.clone(), cx)
            })
        });
        assert_eq!(recording.transcripts(), original);

        recording.window.update_view(|_, _, cx| {
            crate::application::lock::install_for_test(recording.runtime.clone(), [].into(), cx);
            cx.notify();
        });
        assert!(recording.asks());
        assert_eq!(recording.sent(), sent);

        recording.window.update_view(|_, _, cx| {
            Uploads::global(cx).update(cx, |uploads, cx| uploads.forget(&session, cx))
        });
        assert!(!recording.asks());
        assert_eq!(recording.transcripts(), original);
        recording.close();
    }
}
