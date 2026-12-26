use std::sync::{Arc, Mutex};

use desktop_runtime::{MeetingKind, Result, RuntimeHandle, SessionId};
use serde_json::json;

use super::{StreamObserver, StreamUpdate};
use crate::meeting::model::failure;

pub(super) const INSTRUCTIONS: &str = "

# Note Type

After the summary, add one last line that names the kind of meeting: <note-type>KIND</note-type>
The app removes this line before showing the summary. It is the only text allowed besides the summary, and it must not change the summary.
Judge the kind by what was actually discussed, even when the title says otherwise. KIND is exactly one of:

- one-on-one: two people catching up, coaching, or giving feedback
- team-sync: a team sharing status, updates, or blockers
- interview: a job, research, or press interview
- planning: setting goals, scope, priorities, or a schedule
- customer-call: a conversation with a customer, prospect, or partner
- design-review: feedback on a design, spec, document, or code
- presentation: a talk, demo, lecture, or training
- other: anything else, a mix, or not enough to tell";

const OPEN: &str = "<note-type";
const CLOSE: &str = "</note-type>";
const UNSURE: &str = "other";
const MAX_TAG: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    Kind(MeetingKind),
    Unsure,
    Invalid,
}

impl Answer {
    fn parse(value: &str) -> Self {
        let value = value.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        match MeetingKind::from_key(value) {
            Some(kind) => Self::Kind(kind),
            None if value == UNSURE => Self::Unsure,
            None => Self::Invalid,
        }
    }
}

fn normalized(text: &str) -> String {
    text.to_ascii_lowercase().replace(['_', ' '], "-")
}

fn read(body: &str, close: Option<usize>) -> (usize, Answer) {
    let marker = body.trim_start_matches([':', '=', '"', ' ']);
    let marker = marker.strip_prefix('>').unwrap_or(marker);
    let start = body.len() - marker.len();
    if let Some(close) = close {
        let value = body.get(start..close).unwrap_or_default().trim();
        let answer = Answer::parse(&normalized(value));
        let whole = answer != Answer::Invalid || !value.contains('\n');
        return (if whole { close + CLOSE.len() } else { start }, answer);
    }
    let line = marker
        .split(['\n', '`', '*', '<'])
        .next()
        .unwrap_or_default()
        .trim_end();
    let answer = Answer::parse(&normalized(line));
    if answer != Answer::Invalid || !line.trim_start().contains(char::is_whitespace) {
        return (start + line.len(), answer);
    }
    (start, answer)
}

struct Scan<'a> {
    pieces: Vec<&'a str>,
    answers: Vec<Answer>,
    end: usize,
}

fn scan(text: &str, done: bool) -> Scan<'_> {
    let plain = normalized(text);
    let (mut pieces, mut answers) = (Vec::new(), Vec::new());
    let mut from = 0;
    let mut end = text.len();
    let mut unclosed = false;
    for (at, _) in plain.match_indices('<') {
        if at < from {
            continue;
        }
        let tail = &plain[at..];
        if OPEN.starts_with(tail) || CLOSE.starts_with(tail) {
            if !done {
                end = at;
                break;
            }
            let closes_answer = unclosed && text[from..at].trim().is_empty();
            if closes_answer || tail.len() >= "<note-".len() {
                pieces.push(&text[from..at]);
                from = text.len();
                break;
            }
        }
        if tail.starts_with(CLOSE) {
            pieces.push(&text[from..at]);
            from = at + CLOSE.len();
            continue;
        }
        let inside = at + OPEN.len();
        let longer_name = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if !tail.starts_with(OPEN) || text.as_bytes().get(inside).is_some_and(longer_name) {
            continue;
        }
        let limit = inside + MAX_TAG + CLOSE.len();
        let window = &plain[inside..plain.floor_char_boundary(limit)];
        let close = window.find(CLOSE);
        if close.is_none() && !done && plain.len() <= limit {
            end = at;
            break;
        }
        let (length, answer) = read(&text[inside..], close);
        pieces.push(&text[from..at]);
        answers.push(answer);
        unclosed = close.is_none();
        from = inside + length;
    }
    pieces.push(&text[from..end]);
    Scan {
        pieces,
        answers,
        end,
    }
}

pub(super) fn split(text: &str) -> (String, Answer) {
    let Scan {
        pieces,
        mut answers,
        ..
    } = scan(text, true);
    let mut pieces = pieces.into_iter();
    let mut summary = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        append(&mut summary, piece);
    }
    if answers.is_empty()
        && let Some((rest, answer)) = labelled(&summary)
    {
        summary.truncate(rest.len());
        answers.push(answer);
    }
    let answer = match answers.split_first() {
        Some((first, rest)) if rest.iter().all(|other| other == first) => *first,
        _ => Answer::Invalid,
    };
    (summary, answer)
}

fn append(summary: &mut String, mut after: &str) {
    while let Some((length, rest)) = unwrap(summary.trim_end(), after.trim_start()) {
        after = rest;
        summary.truncate(length);
    }
    if after.trim().is_empty() {
        let before = summary.trim_end();
        let length = before
            .strip_suffix("\n---")
            .unwrap_or(before)
            .trim_end()
            .len();
        summary.truncate(length);
    } else if summary.trim().is_empty() {
        summary.clear();
        summary.push_str(after.trim_start());
    } else {
        summary.push_str(after);
    }
}

fn unwrap<'a>(before: &str, after: &'a str) -> Option<(usize, &'a str)> {
    if let Some(after) = after.strip_prefix("```") {
        let line = before.rfind('\n').map_or(0, |at| at + 1);
        return before[line..].starts_with("```").then_some((line, after));
    }
    ["**", "`"]
        .into_iter()
        .find_map(|mark| Some((before.strip_suffix(mark)?.len(), after.strip_prefix(mark)?)))
}

fn labelled(text: &str) -> Option<(&str, Answer)> {
    let text = text.trim_end();
    let line = text.rfind('\n').map_or(0, |at| at + 1);
    let answer = normalized(&text[line..].replace(['*', '`', '#'], ""));
    let value = answer
        .trim_start_matches('-')
        .strip_prefix("note-type")?
        .trim_start_matches('-')
        .strip_prefix(':')?;
    match Answer::parse(value) {
        Answer::Invalid => None,
        answer => Some((text[..line].trim_end(), answer)),
    }
}

pub(super) fn hide(observe: StreamObserver) -> (StreamObserver, impl FnOnce()) {
    let held = Arc::new(Mutex::new(String::new()));
    let release = {
        let held = held.clone();
        move |text: &str, done: bool| {
            let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
            held.push_str(text);
            let Scan { pieces, end, .. } = scan(&held, done);
            let shown = pieces.concat();
            held.drain(..end);
            shown
        }
    };
    let finish = {
        let (release, observe) = (release.clone(), observe.clone());
        move || {
            let text = release("", true);
            if !text.is_empty() {
                observe(StreamUpdate {
                    task: 0,
                    text,
                    reasoning: String::new(),
                    tools: Vec::new(),
                });
            }
        }
    };
    let observe: StreamObserver = Arc::new(move |update| {
        let text = release(&update.text, false);
        if !text.is_empty() || !update.reasoning.is_empty() || !update.tools.is_empty() {
            observe(StreamUpdate { text, ..update });
        }
    });
    (observe, finish)
}

pub(super) async fn save(
    runtime: &RuntimeHandle,
    session: SessionId,
    answer: Answer,
) -> Result<()> {
    let (sql, params) = match answer {
        Answer::Kind(kind) => (
            "INSERT INTO session_meeting_kinds (session_id, kind)
             SELECT id, ?2 FROM sessions WHERE id = ?1 AND deleted_at IS NULL
             ON CONFLICT(session_id) DO UPDATE SET kind = excluded.kind,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE kind <> excluded.kind",
            vec![json!(session), json!(kind.key())],
        ),
        Answer::Unsure => (
            "DELETE FROM session_meeting_kinds WHERE session_id = ?
             AND EXISTS (SELECT 1 FROM sessions WHERE id = session_meeting_kinds.session_id AND deleted_at IS NULL)",
            vec![json!(session)],
        ),
        Answer::Invalid => return Ok(()),
    };
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(sql.into(), params)
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUMMARY: &str = "Pricing\n\n- Ship the page on Thursday";

    #[tokio::test]
    async fn a_kind_arriving_after_its_note_was_deleted_is_not_saved() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let execute = async |sql: &'static str| {
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        };
        execute(
            "INSERT INTO sessions (id, deleted_at)
             VALUES ('live', NULL), ('deleted', '2026-12-24'), ('undoable', '2026-12-24')",
        )
        .await;
        execute(
            "INSERT INTO session_meeting_kinds (session_id, kind) VALUES ('undoable', 'planning')",
        )
        .await;
        for id in ["live", "deleted", "undoable", "purged"] {
            save(
                &runtime,
                SessionId(id.into()),
                Answer::Kind(MeetingKind::Interview),
            )
            .await
            .unwrap();
        }
        save(&runtime, SessionId("undoable".into()), Answer::Unsure)
            .await
            .unwrap();
        assert_eq!(
            execute("SELECT session_id, kind FROM session_meeting_kinds ORDER BY session_id").await,
            [
                json!({"session_id": "live", "kind": "interview"}),
                json!({"session_id": "undoable", "kind": "planning"}),
            ]
        );
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn the_note_type_is_read_and_never_left_in_the_summary() {
        let interview = Answer::Kind(MeetingKind::Interview);
        for (reply, answer) in [
            ("{}\n\n<note-type>interview</note-type>", interview),
            ("<note-type>interview</note-type>\n\n{}", interview),
            ("{}\n<Note_Type> Interview </Note_Type>\n", interview),
            ("{}\n\n`<note-type>interview</note-type>`", interview),
            ("{}\n\n**<note-type>interview</note-type>**", interview),
            (
                "{}\n\n```xml\n<note-type>interview</note-type>\n```",
                interview,
            ),
            ("{}\n\n---\n\n<note-type>interview</note-type>", interview),
            ("{}\n\n<note-type>\ninterview\n</note-type>", interview),
            ("{}\n\n<note-type>interview", interview),
            ("{}\n\n<note-type: interview/>", interview),
            ("{}\n\n**Note type:** interview", interview),
            (
                "{}\n\n<note-type>customer call</note-type>",
                Answer::Kind(MeetingKind::CustomerCall),
            ),
            ("{}\n\n<note-type>other</note-type>", Answer::Unsure),
            (
                "{}\n\n<note-type>board-meeting</note-type>",
                Answer::Invalid,
            ),
            ("{}\n\n<note-type>🎤</note-type>", Answer::Invalid),
            (
                "{}\n\n<note-type>interview, because the candidate was asked about Rust</note-type>",
                Answer::Invalid,
            ),
            (
                "{}\n\n<note-type>interview</note-type>\n<note-type>planning</note-type>",
                Answer::Invalid,
            ),
            ("{}\n\n<note-type></note-type>", Answer::Invalid),
            ("<note-type>\n{}\n</note-type>", Answer::Invalid),
            ("<note-type>{}</note-type>", Answer::Invalid),
            ("{}\n\n<note-type", Answer::Invalid),
            ("{}\n\n<note-ty", Answer::Invalid),
            ("{}\n\n<note-type>interview</note-ty", interview),
            ("{}\n\n<note-type>interview</", interview),
            ("{}\n<Note_Type> Interview </No", interview),
            ("{}\n\n<note-type>interview\n</", interview),
            ("{}\n\n<note-type>planning-retro", Answer::Invalid),
            ("{}", Answer::Invalid),
        ] {
            let reply = reply.replace("{}", SUMMARY);
            assert_eq!(split(&reply), (SUMMARY.into(), answer), "{reply:?}");
        }
    }

    #[test]
    fn a_summary_without_a_note_type_is_kept_byte_for_byte() {
        for summary in [
            "  - item\n\n```\n<note>x</note>\n```\n\n---\n",
            "# Notes\n\nNote type: we have not agreed on one",
            "- Bob asked which note type to use\n",
            "Use `<note-types>` or <note-type-list> for the list, not <",
            "Close it with </",
            "The answer was </no",
        ] {
            assert_eq!(split(summary), (summary.into(), Answer::Invalid));
        }
    }

    #[test]
    fn the_note_type_never_shows_while_the_summary_streams() {
        let long = "x ".repeat(MAX_TAG);
        for (reply, expected) in [
            (
                format!("{SUMMARY} <b> and <note>\n\n<note-type>planning</note-type>"),
                format!("{SUMMARY} <b> and <note>\n\n"),
            ),
            (
                format!("<note-type>planning</note-type>{SUMMARY}"),
                SUMMARY.to_owned(),
            ),
            (
                format!("<note-type>\n{SUMMARY}\n</note-type>"),
                format!("\n{SUMMARY}\n"),
            ),
            (
                format!("{SUMMARY}\n<note-type>{long}"),
                format!("{SUMMARY}\n{long}"),
            ),
            (
                format!("{SUMMARY}\n<note-type>planning"),
                format!("{SUMMARY}\n"),
            ),
            (format!("{SUMMARY}\n<note-ty"), format!("{SUMMARY}\n")),
            (
                format!("{SUMMARY}\n<Note_Type> Interview </No"),
                format!("{SUMMARY}\n "),
            ),
            (
                format!("{SUMMARY}\n\n<note-type>interview\n</"),
                format!("{SUMMARY}\n\n\n"),
            ),
            (
                format!("<note-type>interview</note-type>{SUMMARY} </"),
                format!("{SUMMARY} </"),
            ),
            (format!("{SUMMARY} <"), format!("{SUMMARY} <")),
        ] {
            for size in [1, 3, 1000] {
                let shown = Arc::new(Mutex::new(String::new()));
                let (observe, finish) = hide({
                    let shown = shown.clone();
                    Arc::new(move |update| shown.lock().unwrap().push_str(&update.text))
                });
                for chunk in reply.chars().collect::<Vec<_>>().chunks(size) {
                    observe(StreamUpdate {
                        task: 0,
                        text: chunk.iter().collect(),
                        reasoning: String::new(),
                        tools: Vec::new(),
                    });
                }
                finish();
                assert_eq!(*shown.lock().unwrap(), expected);
            }
        }
    }
}
