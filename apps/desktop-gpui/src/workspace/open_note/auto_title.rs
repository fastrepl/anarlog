//! Shipping's title task: once a summary is saved, an untitled note gets a short title from the
//! model that wrote the summary. A title the person saved or is typing always wins, and a
//! failure leaves the note untitled.

use std::sync::Arc;

use desktop_runtime::{
    CancellationToken, DocumentSnapshot, RenameSession, Result, RuntimeHandle, ServiceError,
    SessionId, SessionSummary,
};
use serde_json::{Value, json};

use crate::meeting::{
    ai::{ProviderAdapter, generate_with},
    model::failure,
};

/// Shipping's `GENERATED_TITLE_MAX_LENGTH`.
const MAX_CHARS: usize = 160;

/// Names the summary's note from it while the note is untitled, returning the title it gave the
/// note while the note still holds it. `edited` reports whether the person changed the title or a
/// summary since the summary job started. Once the title arrives the note is read again, and the
/// rename runs only while it is still untitled, conditional on that read, so a title saved
/// meanwhile wins and an unrelated change to the note doesn't cost the title.
pub(super) async fn name_untitled(
    runtime: &RuntimeHandle,
    provider: &dyn ProviderAdapter,
    summary: &DocumentSnapshot,
    language: Option<String>,
    edited: impl Fn() -> bool,
    cancellation: CancellationToken,
) -> Result<Option<Arc<str>>> {
    let session = summary.session_id.clone();
    if untitled(runtime, &session, &cancellation, &edited)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let note = serde_json::from_str(&summary.body)
        .map_err(failure)
        .and_then(|body| anlg_tiptap::tiptap_json_to_md(&body).map_err(failure))?;
    let system = anlg_template_app::render(anlg_template_app::Template::TitleSystem(
        anlg_template_app::TitleSystem { language },
    ))
    .map_err(failure)?;
    let prompt = anlg_template_app::render(anlg_template_app::Template::TitleUser(
        anlg_template_app::TitleUser {
            enhanced_note: note,
        },
    ))
    .map_err(failure)?;
    let reply = generate_with(
        provider,
        session.clone(),
        system,
        prompt,
        None,
        cancellation.clone(),
        Arc::new(|_| {}),
    )
    .await?;
    let title =
        parse(&reply).ok_or_else(|| failure("Title provider returned no content for a title."))?;
    if title.chars().count() > MAX_CHARS {
        return Err(failure(format!(
            "Title provider response is invalid: the title is over {MAX_CHARS} characters."
        )));
    }
    let title: Arc<str> = title.into();
    let Some(base) = untitled(runtime, &session, &cancellation, &edited).await? else {
        return Ok(None);
    };
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let named = runtime
        .rename_session(RenameSession {
            base,
            title: title.clone(),
        })?
        .receive()
        .await?;
    Ok((named.summary.title == title).then_some(title))
}

/// The note's stored session while it is untitled and the person hasn't edited it.
async fn untitled(
    runtime: &RuntimeHandle,
    session: &SessionId,
    cancellation: &CancellationToken,
    edited: &impl Fn() -> bool,
) -> Result<Option<SessionSummary>> {
    let stored = runtime
        .open_session(session.clone(), cancellation.clone())?
        .receive()
        .await?
        .summary;
    Ok((is_untitled(&stored.title) && !edited()).then_some(stored))
}

/// An empty title, or the one a new note is saved with (`Shell::create`), in English or the
/// active locale.
fn is_untitled(title: &str) -> bool {
    let title = title.trim();
    title.is_empty()
        || title.eq_ignore_ascii_case("untitled note")
        || title == crate::i18n::t_for(crate::i18n::active_locale(), "Untitled Note")
}

/// Reports a title that couldn't be generated or saved, once, like a failed summary, and returns
/// the reported `error_code`. A cancelled job, a busy queue and a title saved meanwhile are not
/// failures.
pub(super) fn record_failure(is_auto: bool, provider: &str, error: &ServiceError) -> Option<Value> {
    if matches!(
        error,
        ServiceError::Cancelled | ServiceError::Busy | ServiceError::Conflict
    ) {
        return None;
    }
    let [failure_stage, error_code, retryable, attempt] =
        crate::telemetry::failure_properties(error, "generation");
    let code = error_code.1.clone();
    crate::telemetry::track(
        "title_generation_failed",
        &[
            ("is_auto", json!(is_auto)),
            ("llm_provider", json!(provider)),
            failure_stage,
            error_code,
            retryable,
            attempt,
        ],
    );
    crate::telemetry::capture_operational_error(
        "note_title",
        Some("generation"),
        &error.to_string(),
        Some(provider),
        None,
    );
    Some(code)
}

/// Shipping's `getPersistableGeneratedTitle`: the reply's last line without a label, list marker
/// or wrapping quotes, or `None` when the reply holds no title.
fn parse(reply: &str) -> Option<String> {
    let reply = reply
        .rsplit_once("</think>")
        .map_or(reply, |(_, answer)| answer);
    let line = reply
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())?;
    let mut title = line.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let next = unwrap(strip_marker(strip_label(&title))).to_owned();
        if next == title {
            break;
        }
        title = next;
    }
    (!title.is_empty() && title != "<EMPTY>").then_some(title)
}

fn strip_label(text: &str) -> &str {
    for label in ["final title", "final answer", "title"] {
        if let Some(head) = text.get(..label.len())
            && head.eq_ignore_ascii_case(label)
            && let Some(rest) = text[label.len()..].trim_start().strip_prefix(':')
        {
            return rest.trim_start();
        }
    }
    text
}

fn strip_marker(text: &str) -> &str {
    let numbered = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = if numbered.len() < text.len() {
        numbered.strip_prefix(['.', ')'])
    } else if let Some(rest) = text.strip_prefix(['-', '*']) {
        Some(rest)
    } else {
        let heading = text.trim_start_matches('#');
        (heading.len() < text.len()).then_some(heading)
    };
    match rest {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => text,
    }
}

fn unwrap(text: &str) -> &str {
    for (open, close) in [
        ("**", "**"),
        ("__", "__"),
        ("\"", "\""),
        ("'", "'"),
        ("`", "`"),
        ("\u{201c}", "\u{201d}"),
    ] {
        if let Some(inner) = text
            .strip_prefix(open)
            .and_then(|rest| rest.strip_suffix(close))
        {
            return inner.trim();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use desktop_runtime::{DocumentId, Profile, SessionId};
    use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
    use gpui::{Entity, TestAppContext};
    use tokio::sync::oneshot;

    use super::super::summary::{SummaryEvent, SummaryJobs};
    use super::*;
    use crate::editor::holds::EditorRevisions;
    use crate::meeting::ai::{AiServices, Part, ProviderEvent, Request};
    use crate::meeting::ai_view::AiViewServices;

    const SUMMARY: &str = "# Pricing\n\n- Ship the pricing page next week after legal review";

    /// Writes `SUMMARY` for a summary request and `title` for a title request, which waits for
    /// `gate` when one is set.
    struct Provider {
        title: Result<String>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
        title_requests: AtomicUsize,
    }

    impl ProviderAdapter for Provider {
        fn stream(
            &self,
            request: Request,
        ) -> BoxFuture<'static, Result<BoxStream<'static, Result<ProviderEvent>>>> {
            let titling = request.messages.iter().any(|message| {
                message.parts.iter().any(|part| {
                    matches!(part, Part::Text { text } if text.contains("title for a meeting note"))
                })
            });
            let (reply, gate) = if titling {
                self.title_requests.fetch_add(1, Ordering::SeqCst);
                (self.title.clone(), self.gate.lock().unwrap().take())
            } else {
                (Ok(SUMMARY.to_owned()), None)
            };
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                let text = reply?;
                Ok(futures::stream::once(async move { Ok(ProviderEvent::Text(text)) }).boxed())
            })
        }
    }

    struct Fixture {
        runtime: RuntimeHandle,
        provider: Arc<Provider>,
        resolves: Arc<AtomicUsize>,
        jobs: Entity<SummaryJobs>,
        events: Arc<Mutex<Vec<SummaryEvent>>>,
        _subscription: gpui::Subscription,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new(cx: &mut TestAppContext, title: Result<String>) -> Self {
            cx.executor().allow_parking();
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let provider = Arc::new(Provider {
                title,
                gate: Mutex::new(None),
                title_requests: AtomicUsize::new(0),
            });
            let resolves = Arc::new(AtomicUsize::new(0));
            let ai = Arc::new(
                AiServices::new(
                    runtime.clone(),
                    Arc::new({
                        let provider = provider.clone();
                        let resolves = resolves.clone();
                        move |_| {
                            resolves.fetch_add(1, Ordering::SeqCst);
                            let provider: Arc<dyn ProviderAdapter> = provider.clone();
                            Box::pin(async move { Ok(provider) })
                        }
                    }),
                    Arc::new(|_, _, _| Box::pin(async { Ok(serde_json::Value::Null) })),
                    Arc::new(|_| false),
                )
                .unwrap(),
            );
            let events = Arc::new(Mutex::new(Vec::new()));
            let (jobs, subscription) = cx.update(|cx| {
                cx.set_global(AiViewServices {
                    ai,
                    context: crate::meeting::context::resolver(runtime.clone()),
                    approvals: crate::meeting::tools::Approvals::default(),
                });
                let jobs = SummaryJobs::global(cx);
                let events = events.clone();
                let subscription = cx.subscribe(&jobs, move |_, event, _| {
                    events.lock().unwrap().push(event.clone());
                });
                (jobs, subscription)
            });
            Self {
                runtime,
                provider,
                resolves,
                jobs,
                events,
                _subscription: subscription,
                _directory: directory,
            }
        }

        fn sql(&self, query: &'static str, params: Vec<Value>) -> Vec<Value> {
            futures::executor::block_on(
                self.runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        }

        /// A note long enough to summarize, with an empty summary to generate into.
        fn note(&self, id: &str, title: &str) -> SessionId {
            let words = "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>();
            self.sql(
                "INSERT INTO sessions(id,title) VALUES (?,?)",
                vec![json!(id), json!(title)],
            );
            self.sql(
                "INSERT INTO transcripts(id,session_id,words_json) VALUES (?,?,?)",
                vec![
                    json!(format!("t-{id}")),
                    json!(id),
                    json!(json!(words).to_string()),
                ],
            );
            self.sql(
                "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES (?,?,'summary','','Summary','prosemirror_json',?)",
                vec![
                    json!(format!("d-{id}")),
                    json!(id),
                    json!(json!({"type": "doc", "content": []}).to_string()),
                ],
            );
            SessionId(id.into())
        }

        fn title(&self, session: &SessionId) -> Value {
            self.sql(
                "SELECT title FROM sessions WHERE id = ?",
                vec![json!(session.0.as_ref())],
            )[0]["title"]
                .clone()
        }

        fn gate(&self) -> oneshot::Sender<()> {
            let (open, gate) = oneshot::channel();
            *self.provider.gate.lock().unwrap() = Some(gate);
            open
        }

        fn summarize(&self, cx: &mut TestAppContext, session: &SessionId) {
            let runtime = self.runtime.clone();
            let session = session.clone();
            self.jobs.update(cx, |jobs, cx| {
                let document = Some(DocumentId(format!("d-{}", session.0).into()));
                assert!(jobs.start_manual_for_test(runtime, session, document, cx));
            });
        }

        fn wait(&self, cx: &mut TestAppContext, done: impl Fn(&mut TestAppContext) -> bool) {
            for _ in 0..1000 {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                if done(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the summary job did not settle");
        }

        fn finished(&self, cx: &mut TestAppContext, session: &SessionId) {
            let jobs = self.jobs.clone();
            self.wait(cx, |cx| cx.read(|cx| jobs.read(cx).job(session).is_none()));
        }

        fn completed_title(&self, session: &SessionId) -> Option<String> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .find_map(|event| match event {
                    SummaryEvent::Completed {
                        session: completed,
                        title,
                        ..
                    } if completed == session => Some(title.clone()),
                    _ => None,
                })
        }
    }

    #[gpui::test]
    fn untitled_note_is_named_after_its_summary_by_the_model_that_wrote_it(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(cx, Ok("Title: **Pricing page launch**".into()));
        let session = fixture.note("s", "");

        fixture.summarize(cx, &session);
        fixture.finished(cx, &session);

        assert_eq!(fixture.title(&session), json!("Pricing page launch"));
        assert_eq!(
            fixture.completed_title(&session).as_deref(),
            Some("Pricing page launch")
        );
        assert_eq!(fixture.provider.title_requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.resolves.load(Ordering::SeqCst),
            1,
            "the title must reuse the summary's provider"
        );
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn generated_title_never_replaces_a_title_the_person_saved_or_edited(cx: &mut TestAppContext) {
        let fixture = Fixture::new(cx, Ok("Pricing page launch".into()));

        let titled = fixture.note("titled", "Board sync");
        fixture.summarize(cx, &titled);
        fixture.finished(cx, &titled);
        assert_eq!(fixture.title(&titled), json!("Board sync"));
        assert_eq!(fixture.provider.title_requests.load(Ordering::SeqCst), 0);

        // Saved while the title was being generated.
        let saved = fixture.note("saved", "");
        let open = fixture.gate();
        fixture.summarize(cx, &saved);
        let provider = fixture.provider.clone();
        fixture.wait(cx, |_| provider.gate.lock().unwrap().is_none());
        let base = futures::executor::block_on(
            fixture
                .runtime
                .open_session(saved.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary;
        futures::executor::block_on(
            fixture
                .runtime
                .rename_session(RenameSession {
                    base,
                    title: "Q3 planning".into(),
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        open.send(()).unwrap();
        fixture.finished(cx, &saved);
        assert_eq!(fixture.title(&saved), json!("Q3 planning"));
        assert_eq!(
            fixture.completed_title(&saved).as_deref(),
            Some("Q3 planning")
        );

        // Typed, not yet saved, while the title was being generated.
        let typed = fixture.note("typed", "");
        let open = fixture.gate();
        fixture.summarize(cx, &typed);
        fixture.wait(cx, |_| provider.gate.lock().unwrap().is_none());
        cx.update(|cx| EditorRevisions::record_title_edit(&typed, cx));
        open.send(()).unwrap();
        fixture.finished(cx, &typed);
        assert_eq!(fixture.title(&typed), json!(""));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    /// New notes are saved titled "Untitled note", which the title step took for a title the
    /// person chose, so notes started with New note or Record were never named.
    #[gpui::test]
    fn a_new_note_still_titled_untitled_note_is_named_after_its_summary(cx: &mut TestAppContext) {
        let fixture = Fixture::new(cx, Ok("Pricing page launch".into()));
        let session = fixture.note("s", "Untitled note");

        fixture.summarize(cx, &session);
        fixture.finished(cx, &session);

        assert_eq!(fixture.title(&session), json!("Pricing page launch"));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_note_changed_while_its_title_is_generated_is_still_named(cx: &mut TestAppContext) {
        let fixture = Fixture::new(cx, Ok("Pricing page launch".into()));
        let session = fixture.note("s", "");
        let open = fixture.gate();
        fixture.summarize(cx, &session);
        let provider = fixture.provider.clone();
        fixture.wait(cx, |_| provider.gate.lock().unwrap().is_none());

        fixture.sql(
            "UPDATE sessions SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = ?",
            vec![json!(session.0.as_ref())],
        );
        open.send(()).unwrap();
        fixture.finished(cx, &session);

        assert_eq!(fixture.title(&session), json!("Pricing page launch"));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn failed_title_leaves_the_note_untitled_and_is_reported_with_a_reason_code(
        cx: &mut TestAppContext,
    ) {
        let error = failure("OpenAI request failed: HTTP 429 Too Many Requests");
        let fixture = Fixture::new(cx, Err(error));
        let session = fixture.note("s", "");

        fixture.summarize(cx, &session);
        fixture.finished(cx, &session);

        assert_eq!(fixture.title(&session), json!(""));
        assert_eq!(fixture.completed_title(&session).as_deref(), Some(""));

        let summary = futures::executor::block_on(
            fixture
                .runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let document: DocumentSnapshot = serde_json::from_value(
            fixture.sql(
                "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE session_id = ?",
                vec![json!(summary.summary.id.0.as_ref())],
            )[0]
                .clone(),
        )
        .unwrap();
        let error = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(name_untitled(
                &fixture.runtime,
                fixture.provider.as_ref(),
                &document,
                None,
                || false,
                CancellationToken::new(),
            ))
            .unwrap_err();
        assert_eq!(
            record_failure(true, "openai", &error),
            Some(json!("rate_limited"))
        );
        assert_eq!(
            record_failure(true, "openai", &ServiceError::Conflict),
            None,
            "a title saved meanwhile is not a failure"
        );
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_job_cancelled_as_its_title_arrives_leaves_the_note_untitled(cx: &mut TestAppContext) {
        let fixture = Fixture::new(cx, Ok("Pricing page launch".into()));
        let session = fixture.note("s", "");
        let document: DocumentSnapshot = serde_json::from_value(
            fixture.sql(
                "SELECT id, session_id, body_format, body, updated_at FROM session_documents WHERE session_id = ?",
                vec![json!(session.0.as_ref())],
            )[0]
                .clone(),
        )
        .unwrap();
        let cancellation = CancellationToken::new();
        let checks = AtomicUsize::new(0);
        // Cancelled at the last check before the write, after the title arrived.
        let edited = || {
            if checks.fetch_add(1, Ordering::SeqCst) == 1 {
                cancellation.cancel();
            }
            false
        };

        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(name_untitled(
                &fixture.runtime,
                fixture.provider.as_ref(),
                &document,
                None,
                edited,
                cancellation.clone(),
            ));

        assert!(matches!(result, Err(ServiceError::Cancelled)));
        assert_eq!(fixture.provider.title_requests.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.title(&session), json!(""));
        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }
}
