use std::ops::Range;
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

fn find(original: &str) -> Option<(Range<usize>, Answer)> {
    let text = normalized(original);
    let start = text.find(OPEN)?;
    let inside = start + OPEN.len();
    if let Some(close) = text[inside..].find(CLOSE).filter(|at| *at <= MAX_TAG) {
        let close = inside + close;
        let answer = Answer::parse(&text[inside..close]);
        if answer != Answer::Invalid || !text[inside..close].contains('\n') {
            return Some((start..close + CLOSE.len(), answer));
        }
    }
    let rest = text[inside..].trim_start_matches([':', '=', '"', '>', '-']);
    let key = MeetingKind::ALL
        .into_iter()
        .map(MeetingKind::key)
        .chain([UNSURE])
        .find(|key| {
            rest.strip_prefix(key)
                .is_some_and(|after| !after.starts_with(|c: char| c.is_ascii_alphanumeric()))
        });
    let after = &rest[key.map_or(0, str::len)..];
    let after = if key.is_some() {
        after.trim_start_matches(['"', '/', '>'])
    } else {
        after
    };
    Some((
        start..text.len() - after.len(),
        key.map_or(Answer::Invalid, Answer::parse),
    ))
}

pub(super) fn split(text: &str) -> (String, Answer) {
    let mut summary = text.to_owned();
    let mut answers = Vec::new();
    while let Some((range, answer)) = find(&summary) {
        summary = join(&summary[..range.start], &summary[range.end..]);
        answers.push(answer);
    }
    while let Some(at) = normalized(&summary).find(CLOSE) {
        summary = join(&summary[..at], &summary[at + CLOSE.len()..]);
    }
    if answers.is_empty()
        && let Some((rest, answer)) = labelled(&summary)
    {
        summary = rest.to_owned();
        answers.push(answer);
    }
    let answer = match answers.split_first() {
        Some((first, rest)) if rest.iter().all(|other| other == first) => *first,
        _ => Answer::Invalid,
    };
    (summary, answer)
}

fn join(before: &str, after: &str) -> String {
    if let Some((before, after)) = unwrap(before.trim_end(), after.trim_start()) {
        return join(before, after);
    }
    if after.trim().is_empty() {
        let before = before.trim_end();
        return before
            .strip_suffix("\n---")
            .unwrap_or(before)
            .trim_end()
            .to_owned();
    }
    if before.trim().is_empty() {
        return after.trim_start().to_owned();
    }
    format!("{before}{after}")
}

fn unwrap<'a>(before: &'a str, after: &'a str) -> Option<(&'a str, &'a str)> {
    if let Some(after) = after.strip_prefix("```") {
        let line = before.rfind('\n').map_or(0, |at| at + 1);
        return before[line..]
            .starts_with("```")
            .then_some((&before[..line], after));
    }
    ["**", "`"]
        .into_iter()
        .find_map(|mark| Some((before.strip_suffix(mark)?, after.strip_prefix(mark)?)))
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

pub(super) fn hide(observe: StreamObserver) -> StreamObserver {
    let held = Mutex::new(String::new());
    Arc::new(move |update| {
        let text = {
            let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
            held.push_str(&update.text);
            release(&mut held)
        };
        if !text.is_empty() || !update.reasoning.is_empty() || !update.tools.is_empty() {
            observe(StreamUpdate { text, ..update });
        }
    })
}

fn release(held: &mut String) -> String {
    let mut shown = String::new();
    loop {
        let text = normalized(held);
        let Some(start) = text.find(OPEN) else {
            let partial = (1..OPEN.len())
                .rev()
                .find(|length| text.ends_with(&OPEN[..*length]))
                .unwrap_or_default();
            let rest = held.split_off(held.len() - partial);
            shown.push_str(&std::mem::replace(held, rest));
            return shown;
        };
        shown.extend(held.drain(..start));
        let body = &text[start + OPEN.len()..];
        if !body.contains(CLOSE) && body.len() <= MAX_TAG + CLOSE.len() {
            return shown;
        }
        let (range, _) = find(held).expect("held text starts with a tag");
        held.drain(..range.end);
    }
}

pub(super) async fn save(
    runtime: &RuntimeHandle,
    session: SessionId,
    answer: Answer,
) -> Result<()> {
    let (sql, params) = match answer {
        Answer::Kind(kind) => (
            "INSERT INTO session_meeting_kinds (session_id, kind) VALUES (?, ?)
             ON CONFLICT(session_id) DO UPDATE SET kind = excluded.kind,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE kind <> excluded.kind",
            vec![json!(session), json!(kind.key())],
        ),
        Answer::Unsure => (
            "DELETE FROM session_meeting_kinds WHERE session_id = ?",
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

    const SUMMARY: &str = "# Pricing

- Ship the page on Thursday";

    #[test]
    fn the_note_type_is_read_and_never_left_in_the_summary() {
        let interview = Answer::Kind(MeetingKind::Interview);
        for (reply, answer) in [
            (
                "{}

<note-type>interview</note-type>",
                interview,
            ),
            (
                "<note-type>interview</note-type>

{}",
                interview,
            ),
            (
                "{}
<Note_Type> Interview </Note_Type>
",
                interview,
            ),
            (
                "{}

`<note-type>interview</note-type>`",
                interview,
            ),
            (
                "{}

**<note-type>interview</note-type>**",
                interview,
            ),
            (
                "{}

```xml
<note-type>interview</note-type>
```",
                interview,
            ),
            (
                "{}

---

<note-type>interview</note-type>",
                interview,
            ),
            (
                "{}

<note-type>
interview
</note-type>",
                interview,
            ),
            (
                "{}

<note-type>interview",
                interview,
            ),
            (
                "{}

<note-type: interview/>",
                interview,
            ),
            (
                "{}

**Note type:** interview",
                interview,
            ),
            (
                "{}

<note-type>customer call</note-type>",
                Answer::Kind(MeetingKind::CustomerCall),
            ),
            (
                "{}

<note-type>other</note-type>",
                Answer::Unsure,
            ),
            (
                "{}

<note-type>board-meeting</note-type>",
                Answer::Invalid,
            ),
            (
                "{}

<note-type>🎤</note-type>",
                Answer::Invalid,
            ),
            (
                "{}

<note-type>interview, because the candidate was asked about Rust</note-type>",
                Answer::Invalid,
            ),
            (
                "{}

<note-type>interview</note-type>
<note-type>planning</note-type>",
                Answer::Invalid,
            ),
            (
                "{}

<note-type></note-type>",
                Answer::Invalid,
            ),
            (
                "<note-type>
{}
</note-type>",
                Answer::Invalid,
            ),
            (
                "{}

<note-type",
                Answer::Invalid,
            ),
            ("{}", Answer::Invalid),
        ] {
            let reply = reply.replace("{}", SUMMARY);
            assert_eq!(split(&reply), (SUMMARY.into(), answer), "{reply:?}");
        }
    }

    #[test]
    fn a_summary_without_a_note_type_is_kept_byte_for_byte() {
        for summary in [
            "  - item

```
<note>x</note>
```

---
",
            "# Notes

Note type: we have not agreed on one",
            "- Bob asked which note type to use
",
        ] {
            assert_eq!(split(summary), (summary.into(), Answer::Invalid));
        }
    }

    #[test]
    fn the_note_type_never_shows_while_the_summary_streams() {
        let long = format!(
            "{SUMMARY}

<note-type>{}",
            "x ".repeat(MAX_TAG)
        );
        for (reply, expected) in [
            (
                format!(
                    "{SUMMARY} <b> and <note>

<note-type>planning</note-type>"
                ),
                format!(
                    "{SUMMARY} <b> and <note>

"
                ),
            ),
            (
                format!("<note-type>planning</note-type>{SUMMARY}"),
                SUMMARY.to_owned(),
            ),
            (
                long,
                format!(
                    "{SUMMARY}

{}",
                    "x ".repeat(MAX_TAG)
                ),
            ),
        ] {
            for size in [1, 3, 1000] {
                let shown = Arc::new(Mutex::new(String::new()));
                let observe = hide({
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
                assert_eq!(*shown.lock().unwrap(), expected);
            }
        }
    }
}
