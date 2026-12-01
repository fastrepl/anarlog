//! Short meeting titles written by the user's language model: for an untitled meeting right
//! after its summary, and for "Rename notes with AI". Titles the user typed or that came from
//! a calendar event or the call window are never replaced after a summary, and any failure
//! keeps the current title.

use std::{sync::Arc, time::Duration};

use desktop_runtime::{
    CancellationToken, RenameSession, Result, RuntimeHandle, SessionId, SessionSummary,
};
use serde_json::Value;

use crate::meeting::{ai::AiServices, model::failure, schedule::provisional_title};

pub(super) const SETTING: &str = "auto_title_meetings";
const TIMEOUT: Duration = Duration::from_secs(60);
const SOURCE_CHARS: usize = 6_000;
const MAX_WORDS: usize = 12;
const MAX_CHARS: usize = 90;

/// Whether `title` is empty, a placeholder or the provisional "<App> · <date> · <time>"
/// title, so a generated title may replace it.
pub(super) fn is_placeholder(title: &str) -> bool {
    provisional_title::is_untitled(title) || provisional_title::is_fallback(title)
}

const SYSTEM: &str = "You name meetings. Reply with only the meeting title: a short, specific, \
descriptive title of at most 8 words, written in the same language as the meeting notes. \
No quotes, no date, no trailing punctuation, no markdown, no explanation.";

fn prompt(source: &str) -> String {
    let source: String = source.chars().take(SOURCE_CHARS).collect();
    format!("Meeting notes:\n\n{source}\n\nTitle:")
}

/// The model's reply as a title, or `None` when it is not usable as one.
pub(super) fn clean(reply: &str) -> Option<String> {
    // Reasoning models may inline their thinking.
    let reply = match reply.rfind("</think>") {
        Some(end) => &reply[end + "</think>".len()..],
        None => reply,
    };
    let line = reply.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut title = line.trim_start_matches(['#', '*', '-', '>', ' ']).trim();
    for prefix in ["meeting title:", "title:"] {
        if title.len() >= prefix.len()
            && title.is_char_boundary(prefix.len())
            && title[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            title = title[prefix.len()..].trim();
        }
    }
    let quotes = ['"', '\'', '`', '“', '”', '‘', '’', '«', '»', '*', '_'];
    let title = title
        .trim_matches(|c: char| quotes.contains(&c) || c.is_whitespace())
        .trim_end_matches(['.', ':', ';', ','])
        .trim_matches(|c: char| quotes.contains(&c) || c.is_whitespace());
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty()
        || title.split(' ').count() > MAX_WORDS
        || title.chars().count() > MAX_CHARS
        || is_placeholder(&title)
        || !title.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    Some(title)
}

/// A title written from `source` (a summary, memo or transcript excerpt), or `None` when the
/// reply is not usable as one.
pub(super) async fn title_for(
    ai: &AiServices,
    session: SessionId,
    source: &str,
    cancellation: CancellationToken,
) -> Result<Option<String>> {
    if source.trim().is_empty() {
        return Ok(None);
    }
    let observe: crate::meeting::ai::StreamObserver = Arc::new(|_| {});
    let reply = tokio::time::timeout(
        TIMEOUT,
        ai.generate(
            session,
            SYSTEM.into(),
            prompt(source),
            None,
            cancellation,
            observe,
        ),
    )
    .await
    .map_err(|_| failure("Title generation timed out."))??;
    Ok(clean(&reply))
}

/// After a summary: renames `session` from it when the setting is on and the stored title is
/// a placeholder. Runs inside the summary's AI job, so the model it uses already passed the
/// summary's checks. The rename is conditional on the stored revision, so a title saved in
/// the meantime wins.
pub(super) async fn after_summary(
    runtime: &RuntimeHandle,
    ai: &AiServices,
    session: SessionId,
    summary: &str,
) -> Result<Option<Arc<str>>> {
    let enabled = crate::meeting::config::preferences(runtime)
        .await
        .map(|settings| settings.value(SETTING) != &Value::Bool(false))
        .unwrap_or(true);
    if !enabled || summary.trim().is_empty() {
        return Ok(None);
    }
    let base = stored(runtime, &session).await?;
    if !is_placeholder(&base.title) {
        return Ok(None);
    }
    let Some(title) = title_for(ai, session.clone(), summary, CancellationToken::new()).await?
    else {
        return Ok(None);
    };
    let title: Arc<str> = title.into();
    runtime
        .rename_session(RenameSession {
            base,
            title: title.clone(),
        })?
        .receive()
        .await?;
    Ok(Some(title))
}

pub(super) async fn stored(runtime: &RuntimeHandle, session: &SessionId) -> Result<SessionSummary> {
    Ok(runtime
        .open_session(session.clone(), CancellationToken::new())?
        .receive()
        .await?
        .summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_replies_become_titles_or_are_rejected() {
        for (reply, expected) in [
            (
                "\"Quarterly roadmap review\"",
                Some("Quarterly roadmap review"),
            ),
            (
                "Title: Q3 roadmap planning.\n\nThis title reflects...",
                Some("Q3 roadmap planning"),
            ),
            (
                "<think>The meeting covers hiring</think>\n## **Hiring plan for Q4**",
                Some("Hiring plan for Q4"),
            ),
            ("“Kickoff with Acme”", Some("Kickoff with Acme")),
            ("Untitled", None),
            ("...", None),
            (
                "This meeting was about many different things including the budget and the hiring plan",
                None,
            ),
        ] {
            assert_eq!(clean(reply).as_deref(), expected, "{reply:?}");
        }
    }
}
