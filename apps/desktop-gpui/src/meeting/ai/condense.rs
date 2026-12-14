//! Summaries for providers whose context window can't hold a whole meeting, such as Apple
//! Intelligence's on-device model: the transcript is condensed into notes part by part, and the
//! summary is written from those notes.

use std::sync::Arc;

use anlg_template_app::{EnhanceUser, Segment, Template, Transcript};
use desktop_runtime::{CancellationToken, Result, ServiceError, SessionId};

use super::{Message, Part, ProviderAdapter, Request, Role, StreamObserver, consume};
use crate::meeting::model::failure;

/// Room left in the window for the summary the final request writes.
const SUMMARY_RESERVE: usize = 1024;
/// Condensing rounds before giving up on a meeting whose notes won't shrink into the window.
const MAX_ROUNDS: usize = 4;
const NOTES_INSTRUCTIONS: &str = "You condense one part of a meeting transcript into notes for a later summary. Keep decisions, action items with their owners and deadlines, numbers, names, open questions, and the main points of discussion. Write at most 150 words of plain bullet points in the transcript's language. Output only the notes.";

/// There's no tokenizer for the on-device model, so this errs high: three UTF-8 bytes per token
/// overcounts English and matches one token per CJK character.
fn estimated_tokens(text: &str) -> usize {
    text.len().div_ceil(3)
}

pub(super) fn fits(system: &str, user: &str, window: usize) -> bool {
    estimated_tokens(system) + estimated_tokens(user) + SUMMARY_RESERVE <= window
}

/// The summary prompt with the transcript replaced by notes small enough for `window`.
pub(super) async fn fit(
    provider: &dyn ProviderAdapter,
    system: &str,
    user: EnhanceUser,
    window: usize,
    session: &SessionId,
    cancellation: &CancellationToken,
) -> Result<String> {
    let budget = window / 2;
    let lines = user
        .transcripts
        .iter()
        .flat_map(|transcript| &transcript.segments)
        .map(|segment| format!("{}: {}", segment.speaker, segment.text));
    let mut notes = condense_all(provider, pack(lines, budget), session, cancellation).await?;
    for round in 1..=MAX_ROUNDS {
        let rendered = render(&user, &notes)?;
        if fits(system, &rendered, window) {
            return Ok(rendered);
        }
        if round == MAX_ROUNDS || notes.len() < 2 {
            break;
        }
        notes = condense_all(provider, pack(notes, budget), session, cancellation).await?;
    }
    Err(failure(
        "This meeting is too long for the selected model to summarize. Choose a model with a larger context in Settings → AI → Summaries and chat.",
    ))
}

async fn condense_all(
    provider: &dyn ProviderAdapter,
    parts: Vec<String>,
    session: &SessionId,
    cancellation: &CancellationToken,
) -> Result<Vec<String>> {
    let total = parts.len();
    let mut notes = Vec::with_capacity(total);
    for (index, part) in parts.into_iter().enumerate() {
        let request = Request {
            session: session.clone(),
            messages: vec![
                Message {
                    id: "system".into(),
                    role: Role::System,
                    parts: vec![Part::Text {
                        text: NOTES_INSTRUCTIONS.into(),
                    }],
                },
                Message {
                    id: "part".into(),
                    role: Role::User,
                    parts: vec![Part::Text {
                        text: format!("Part {} of {total}:\n\n{part}", index + 1),
                    }],
                },
            ],
            tools_allowed: false,
            structured: None,
            cancellation: cancellation.clone(),
        };
        let stream = tokio::select! {
            _ = cancellation.cancelled() => return Err(ServiceError::Cancelled),
            result = provider.stream(request) => result?,
        };
        let ignore: StreamObserver = Arc::new(|_| {});
        let text = consume(stream, cancellation, 0, &ignore).await?.text;
        let text = text.trim();
        if text.is_empty() {
            return Err(failure(
                "The selected model returned no notes for part of this meeting.",
            ));
        }
        notes.push(text.to_owned());
    }
    Ok(notes)
}

/// Groups lines in order into parts of at most `budget` estimated tokens, splitting any line
/// that alone exceeds it at whitespace.
fn pack(lines: impl IntoIterator<Item = String>, budget: usize) -> Vec<String> {
    let max_bytes = budget * 3;
    let mut parts = Vec::new();
    let mut current = String::new();
    for line in lines {
        for piece in split(&line, max_bytes) {
            if !current.is_empty() && current.len() + 1 + piece.len() > max_bytes {
                parts.push(std::mem::take(&mut current));
            }
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(piece);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn split(text: &str, max_bytes: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text.trim();
    while rest.len() > max_bytes {
        let mut end = max_bytes;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let cut = rest[..end]
            .rfind(char::is_whitespace)
            .filter(|&at| at > 0)
            .unwrap_or(end);
        pieces.push(rest[..cut].trim_end());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

fn render(user: &EnhanceUser, notes: &[String]) -> Result<String> {
    let mut user = user.clone();
    let total = notes.len();
    user.transcripts = vec![Transcript {
        segments: notes
            .iter()
            .enumerate()
            .map(|(index, text)| Segment {
                text: text.clone(),
                speaker: format!("Notes on part {} of {total}", index + 1),
                start_ms: None,
            })
            .collect(),
        started_at: None,
        ended_at: None,
        now_ms: None,
    }];
    anlg_template_app::render(Template::EnhanceUser(Box::new(user))).map_err(failure)
}
