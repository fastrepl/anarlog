//! Shipping's `apply_session_correction` (`chat/tools/session-correction.ts`) and
//! `move_meeting_contents` (`session/move-contents.ts`) tools.

use std::collections::{HashMap, HashSet};

use desktop_runtime::{CancellationToken, Result, RuntimeHandle};
use serde_json::{Value, json};

use super::{context::markdown, model::failure, tools::Review};

pub struct Request {
    pub explicit_session: bool,
    pub session: Option<String>,
    pub target: String,
    pub summary: Option<String>,
    pub active_summary: Option<String>,
    pub old_text: String,
    pub new_text: String,
    pub dictionary_terms: Vec<String>,
}

fn replace_exact(value: &str, old: &str, new: &str) -> (String, usize) {
    if old.is_empty() {
        return (value.to_owned(), 0);
    }
    (value.replace(old, new), value.matches(old).count())
}

fn word_char(character: char) -> bool {
    character.is_alphanumeric()
}

fn same_ignoring_case(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// `replaceBoundedExact`: case-insensitive whole-word replacement.
fn replace_bounded(value: &str, old: &str, new: &str) -> (String, usize) {
    let chars = value.chars().collect::<Vec<_>>();
    let needle = old.chars().collect::<Vec<_>>();
    if needle.is_empty() {
        return (value.to_owned(), 0);
    }
    let mut out = String::new();
    let mut count = 0;
    let mut index = 0;
    while index < chars.len() {
        let bounded_start = index == 0 || !word_char(chars[index - 1]);
        let end = index + needle.len();
        if bounded_start
            && end <= chars.len()
            && (end == chars.len() || !word_char(chars[end]))
            && chars[index..end]
                .iter()
                .zip(&needle)
                .all(|(a, b)| same_ignoring_case(*a, *b))
        {
            out.push_str(new);
            count += 1;
            index = end;
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    (out, count)
}

fn trim_token(value: &str) -> &str {
    let trimmed = value.trim_matches(|c: char| !word_char(c));
    if trimmed.is_empty() { value } else { trimmed }
}

fn comparable(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| word_char(*c))
        .collect()
}

fn replacement_tokens(value: &str) -> Vec<&str> {
    value
        .split_whitespace()
        .map(trim_token)
        .filter(|token| !token.is_empty())
        .collect()
}

fn comparable_tokens(value: &str) -> Vec<String> {
    replacement_tokens(value)
        .into_iter()
        .map(comparable)
        .filter(|token| !token.is_empty())
        .collect()
}

struct ReplacedSpan {
    anchor: Option<String>,
    removed_ids: Vec<String>,
    added_ids: Vec<String>,
}

struct TranscriptUpdate {
    id: String,
    words: String,
    speaker_hints: String,
    memo: String,
    next_words: String,
    next_speaker_hints: String,
    next_memo: String,
}

/// `buildReplacementWords`: the new tokens share the replaced words' time span.
fn replacement_words(original: &[Value], new: &str, used_ids: &mut HashSet<String>) -> Vec<Value> {
    let tokens = replacement_tokens(new);
    let first = original.first().cloned().unwrap_or_else(|| json!({}));
    let last = original.last().cloned().unwrap_or_else(|| first.clone());
    let start = first["start_ms"].as_f64();
    let end = last["end_ms"].as_f64().or(start);
    let step = match (start, end) {
        (Some(start), Some(end)) => (end - start).max(0.) / tokens.len().max(1) as f64,
        _ => 0.,
    };
    let base = first["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or("word")
        .to_owned();
    tokens
        .iter()
        .enumerate()
        .map(|(index, token)| {
            let mut word = first.clone();
            if index > 0 {
                let mut suffix = index;
                let mut id = format!("{base}:correction:{suffix}");
                while !used_ids.insert(id.clone()) {
                    suffix += 1;
                    id = format!("{base}:correction:{suffix}");
                }
                word["id"] = json!(id);
            }
            word["text"] = json!(token);
            if let Some(start) = start {
                word["start_ms"] = json!((start + step * index as f64).round() as i64);
                word["end_ms"] = json!((start + step * (index + 1) as f64).round() as i64);
            }
            word
        })
        .collect()
}

fn non_empty_word_id(word: &Value) -> Option<String> {
    word["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn non_empty_word_ids(words: &[Value]) -> Vec<String> {
    words.iter().filter_map(non_empty_word_id).collect()
}

fn referenced_hint_word_ids(speaker_hints_json: &str) -> Vec<String> {
    let Ok(hints) = serde_json::from_str::<Vec<Value>>(speaker_hints_json) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for hint in &hints {
        if let Some(word_id) = hint["word_id"].as_str().filter(|id| !id.is_empty()) {
            ids.push(word_id.to_owned());
        }
        if let Ok(value) = super::model::hint_value(hint)
            && let Some(word_ids) = value["word_ids"].as_array()
        {
            for word_id in word_ids
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                ids.push(word_id.to_owned());
            }
        }
    }
    ids
}

fn replace_words(
    words: &[Value],
    old: &str,
    new: &str,
    reserved_ids: impl IntoIterator<Item = String>,
) -> (Vec<Value>, usize, Vec<ReplacedSpan>) {
    let target = comparable_tokens(old);
    let tokens = replacement_tokens(new);
    if target.is_empty() || tokens.is_empty() || target.len() > words.len() {
        return (words.to_vec(), 0, Vec::new());
    }
    let text = |word: &Value| word["text"].as_str().unwrap_or_default().to_owned();
    let mut used_ids: HashSet<String> = non_empty_word_ids(words)
        .into_iter()
        .chain(reserved_ids)
        .collect();
    let mut next = Vec::new();
    let mut spans = Vec::new();
    let mut count = 0;
    let mut index = 0;
    while index < words.len() {
        if target.len() == 1 && tokens.len() == 1 {
            let (replaced, found) = replace_bounded(&text(&words[index]), old, new);
            if found > 0 {
                let mut word = words[index].clone();
                word["text"] = json!(replaced);
                next.push(word);
                count += found;
                index += 1;
                continue;
            }
        }
        let end = index + target.len();
        if end <= words.len()
            && words[index..end]
                .iter()
                .zip(&target)
                .all(|(word, target)| comparable(&text(word)) == *target)
        {
            let original = &words[index..end];
            let replaced = replacement_words(original, new, &mut used_ids);
            let anchor = original.first().and_then(non_empty_word_id);
            let removed_ids = non_empty_word_ids(&original[1..]);
            let added_ids = non_empty_word_ids(&replaced[1..]);
            if !removed_ids.is_empty() || !added_ids.is_empty() {
                spans.push(ReplacedSpan {
                    anchor,
                    removed_ids,
                    added_ids,
                });
            }
            next.extend(replaced);
            index = end;
            count += 1;
            continue;
        }
        next.push(words[index].clone());
        index += 1;
    }
    if count == 0 {
        (words.to_vec(), 0, Vec::new())
    } else {
        let surviving_ids: HashSet<String> = non_empty_word_ids(&next).into_iter().collect();
        for span in &mut spans {
            span.removed_ids.retain(|id| !surviving_ids.contains(id));
        }
        spans.retain(|span| !span.removed_ids.is_empty() || !span.added_ids.is_empty());
        (next, count, spans)
    }
}

fn encode_hint_value(original: &Value, updated: Value) -> Value {
    if original.is_string() {
        Value::String(updated.to_string())
    } else {
        updated
    }
}

/// Keeps `speaker_hints_json` aligned after `replace_words` drops or mints word IDs:
/// drops `provider_speaker_index` hints for removed words, clones the surviving anchor word's
/// `provider_speaker_index` onto minted `:correction:` words, updates `"segment"` assignment
/// word lists, and materializes/re-anchors assignments that pointed at a removed word.
fn reconcile_speaker_hints(
    speaker_hints_json: &str,
    words: &[Value],
    spans: &[ReplacedSpan],
) -> Result<String> {
    if spans.is_empty() || speaker_hints_json.trim().is_empty() {
        return Ok(speaker_hints_json.to_owned());
    }
    let Ok(hints) = serde_json::from_str::<Vec<Value>>(speaker_hints_json) else {
        return Ok(speaker_hints_json.to_owned());
    };
    if hints.is_empty() {
        return Ok(speaker_hints_json.to_owned());
    }

    let mut removed_to_anchor: HashMap<&str, Option<&str>> = HashMap::new();
    let mut added_by_anchor: HashMap<&str, Vec<&str>> = HashMap::new();
    for span in spans {
        let anchor = span.anchor.as_deref();
        for removed in &span.removed_ids {
            removed_to_anchor.insert(removed.as_str(), anchor);
        }
        if let Some(anchor) = anchor
            && !span.added_ids.is_empty()
        {
            added_by_anchor
                .entry(anchor)
                .or_default()
                .extend(span.added_ids.iter().map(String::as_str));
        }
    }
    if removed_to_anchor.is_empty() && added_by_anchor.is_empty() {
        return Ok(speaker_hints_json.to_owned());
    }

    let word_channel_by_id: HashMap<&str, i64> = words
        .iter()
        .filter_map(|word| Some((word["id"].as_str()?, word["channel"].as_i64().unwrap_or(0))))
        .collect();
    let word_inline_speaker_by_id: HashMap<&str, i64> = words
        .iter()
        .filter_map(|word| Some((word["id"].as_str()?, word["speaker_index"].as_i64()?)))
        .collect();
    let mut provider_value_by_word: HashMap<String, Value> = HashMap::new();
    let mut provider_parsed_by_word: HashMap<String, Value> = HashMap::new();
    let mut used_hint_ids: HashSet<String> = HashSet::with_capacity(hints.len());
    for hint in &hints {
        if let Some(id) = hint["id"].as_str() {
            used_hint_ids.insert(id.to_owned());
        }
        if hint["type"].as_str() == Some("provider_speaker_index")
            && let Some(word_id) = hint["word_id"].as_str()
        {
            provider_value_by_word.insert(word_id.to_owned(), hint["value"].clone());
            if let Ok(parsed) = super::model::hint_value(hint) {
                provider_parsed_by_word.insert(word_id.to_owned(), parsed);
            }
        }
    }

    let mut changed = false;
    let mut next_hints = Vec::with_capacity(hints.len());
    for mut hint in hints {
        let hint_type = match hint["type"].as_str() {
            Some("provider_speaker_index") => {
                if hint["word_id"]
                    .as_str()
                    .is_some_and(|word_id| removed_to_anchor.contains_key(word_id))
                {
                    changed = true;
                    continue;
                }
                next_hints.push(hint);
                continue;
            }
            Some("automatic_speaker_assignment") => "automatic_speaker_assignment",
            Some("user_speaker_assignment") => "user_speaker_assignment",
            _ => {
                next_hints.push(hint);
                continue;
            }
        };
        let Ok(mut value) = super::model::hint_value(&hint) else {
            next_hints.push(hint);
            continue;
        };
        if !value.is_object() {
            next_hints.push(hint);
            continue;
        }
        if value["scope"] == "segment" {
            let Some(ids) = value["word_ids"].as_array() else {
                next_hints.push(hint);
                continue;
            };
            let mut updated = Vec::with_capacity(ids.len());
            let mut seen: HashSet<String> = HashSet::with_capacity(ids.len());
            let mut word_ids_changed = false;
            for id in ids.iter().filter_map(Value::as_str) {
                if removed_to_anchor.contains_key(id) {
                    word_ids_changed = true;
                    continue;
                }
                if seen.insert(id.to_owned()) {
                    updated.push(id.to_owned());
                }
                if let Some(added) = added_by_anchor.get(id) {
                    for new_id in added {
                        if seen.insert((*new_id).to_owned()) {
                            updated.push((*new_id).to_owned());
                            word_ids_changed = true;
                        }
                    }
                }
            }
            if updated.is_empty() {
                changed = true;
                continue;
            }
            if word_ids_changed {
                value["word_ids"] = json!(updated);
                hint["value"] = encode_hint_value(&hint["value"], value);
                changed = true;
            }
            if hint["word_id"]
                .as_str()
                .is_some_and(|word_id| removed_to_anchor.contains_key(word_id))
            {
                let next_anchor = updated[0].clone();
                let mut next_id = format!("{next_anchor}:{hint_type}:segment");
                let mut n = 1usize;
                while !used_hint_ids.insert(next_id.clone()) {
                    next_id = format!("{next_anchor}:{hint_type}:segment:{n}");
                    n += 1;
                }
                hint["id"] = json!(next_id);
                hint["word_id"] = json!(next_anchor);
                changed = true;
            }
            next_hints.push(hint);
        } else {
            if let Some(old_id) = hint["word_id"].as_str()
                && let Some(&maybe_anchor) = removed_to_anchor.get(old_id)
            {
                if value.get("scope").is_none_or(|scope| !scope.is_object()) {
                    if value["channel"].as_i64().is_some() {
                        if value.get("scope").and_then(Value::as_str) != Some("speaker") {
                            value["scope"] = json!("speaker");
                        }
                        if value.get("speaker_index").is_none() {
                            value["speaker_index"] = Value::Null;
                        }
                        hint["value"] = encode_hint_value(&hint["value"], value);
                        changed = true;
                    } else {
                        let provider = provider_parsed_by_word.get(old_id);
                        let channel = provider
                            .and_then(|entry| entry["channel"].as_i64())
                            .or_else(|| word_channel_by_id.get(old_id).copied());
                        if let Some(channel) = channel {
                            let speaker_index = match provider {
                                Some(entry) => entry["speaker_index"].as_i64(),
                                None => word_inline_speaker_by_id.get(old_id).copied(),
                            };
                            value["scope"] = json!("speaker");
                            value["channel"] = json!(channel);
                            value["speaker_index"] =
                                speaker_index.map_or(Value::Null, |index| json!(index));
                            hint["value"] = encode_hint_value(&hint["value"], value);
                            changed = true;
                        }
                    }
                }
                if let Some(anchor) = maybe_anchor {
                    hint["word_id"] = json!(anchor);
                    changed = true;
                }
            }
            next_hints.push(hint);
        }
    }

    for span in spans {
        let Some(anchor) = span.anchor.as_deref() else {
            continue;
        };
        if span.added_ids.is_empty() {
            continue;
        }
        let Some(provider_value) = provider_value_by_word.get(anchor) else {
            continue;
        };
        for new_id in &span.added_ids {
            let mut hint_id = format!("{new_id}:provider_speaker_index");
            let mut n = 1usize;
            while !used_hint_ids.insert(hint_id.clone()) {
                hint_id = format!("{new_id}:provider_speaker_index:{n}");
                n += 1;
            }
            next_hints.push(json!({
                "id": hint_id,
                "word_id": new_id,
                "type": "provider_speaker_index",
                "value": provider_value.clone(),
            }));
            changed = true;
        }
    }

    if !changed {
        return Ok(speaker_hints_json.to_owned());
    }
    serde_json::to_string(&next_hints).map_err(failure)
}

/// Shipping's `TEXT_TOKEN_PATTERN`: letters and digits, joined by `'`, `’`, `_` or `-`.
fn text_tokens(value: &str) -> Vec<(String, usize, usize)> {
    let chars = value.char_indices().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !word_char(chars[index].1) {
            index += 1;
            continue;
        }
        let start = chars[index].0;
        let mut end = index;
        loop {
            while end < chars.len() && word_char(chars[end].1) {
                end += 1;
            }
            if end + 1 < chars.len()
                && matches!(chars[end].1, '\'' | '’' | '_' | '-')
                && word_char(chars[end + 1].1)
            {
                end += 1;
                continue;
            }
            break;
        }
        let stop = chars.get(end).map_or(value.len(), |(offset, _)| *offset);
        let token = comparable(&value[start..stop]);
        if !token.is_empty() {
            tokens.push((token, start, stop));
        }
        index = end;
    }
    tokens
}

/// `replaceLoosePhrase`: matches word tokens regardless of case and punctuation.
fn replace_loose(value: &str, old: &str, new: &str) -> (String, usize) {
    let target = comparable_tokens(old);
    let tokens = text_tokens(value);
    if target.is_empty() || target.len() > tokens.len() {
        return (value.to_owned(), 0);
    }
    let mut out = String::new();
    let mut cursor = 0;
    let mut count = 0;
    let mut index = 0;
    while index + target.len() <= tokens.len() {
        if tokens[index..index + target.len()]
            .iter()
            .zip(&target)
            .all(|((token, _, _), target)| token == target)
        {
            out.push_str(&value[cursor..tokens[index].1]);
            out.push_str(new);
            cursor = tokens[index + target.len() - 1].2;
            count += 1;
            index += target.len();
        } else {
            index += 1;
        }
    }
    if count == 0 {
        return (value.to_owned(), 0);
    }
    out.push_str(&value[cursor..]);
    (out, count)
}

fn replace_text(value: &str, old: &str, new: &str) -> (String, usize) {
    let (replaced, count) =
        if comparable_tokens(old).len() == 1 && replacement_tokens(new).len() == 1 {
            replace_bounded(value, old, new)
        } else {
            replace_exact(value, old, new)
        };
    if count > 0 {
        (replaced, count)
    } else {
        replace_loose(value, old, new)
    }
}

/// `normalizeKeywordList`.
fn keywords(terms: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    terms
        .into_iter()
        .map(|term| term.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|term| term.chars().count() >= 2 && seen.insert(term.to_lowercase()))
        .collect()
}

async fn rows(
    runtime: &RuntimeHandle,
    sql: &'static str,
    params: Vec<Value>,
) -> Result<Vec<Value>> {
    runtime
        .read(CancellationToken::new(), move |services| async move {
            services
                .executor
                .execute(sql.into(), params)
                .await
                .map_err(failure)
        })?
        .receive()
        .await
}

fn text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_owned()
}

pub const SHARED_NOTE: &str = "That note is shared, so it can't be changed from another note's chat. Ask the user to open that note and make the change there.";

/// Whether the note is shared: through a link, with people, or in a team workspace.
pub async fn shared(runtime: &RuntimeHandle, note: &str) -> Result<bool> {
    let shared = rows(
        runtime,
        "SELECT EXISTS(SELECT 1 FROM shared_session_cache WHERE session_id = ?1)
            OR EXISTS(SELECT 1 FROM app_settings WHERE id LIKE 'gpui.share.%' AND substr(id, -length(?1) - 1) = '.' || ?1)
            OR EXISTS(SELECT 1 FROM sessions s JOIN workspaces w ON w.id = s.workspace_id WHERE s.id = ?1 AND w.kind <> 'personal')
            AS shared",
        vec![json!(note)],
    )
    .await?;
    Ok(shared.first().and_then(|row| row["shared"].as_i64()) == Some(1))
}

/// The first of `notes` that isn't the open note and is shared. Chat changes such a note only
/// while it's the open note.
pub async fn shared_elsewhere(
    runtime: &RuntimeHandle,
    current: Option<&str>,
    notes: &[&str],
) -> Result<Option<String>> {
    for note in notes.iter().filter(|note| current != Some(**note)) {
        if shared(runtime, note).await? {
            return Ok(Some((*note).to_owned()));
        }
    }
    Ok(None)
}

/// Adds new dictionary terms to the synced preference, returning the ones added.
async fn save_terms(runtime: &RuntimeHandle, terms: Vec<String>) -> Result<Vec<String>> {
    const KEY: &str = "personalization_dictionary_terms";
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let stored = rows(
        runtime,
        "SELECT id, value_json, 0 AS oversized, 0 AS source_rank FROM app_settings WHERE id IN (?1, 'cloudsync_workspace_binding', 'legacy_settings_document', 'legacy_main_values_document') UNION ALL SELECT id, value_json, 0, 1 FROM synced_preferences WHERE id = ?1 ORDER BY id, source_rank",
        vec![json!(KEY)],
    )
    .await?;
    let base = crate::product::settings::decode(&stored)?
        .remove(KEY)
        .ok_or_else(|| failure("Dictionary setting is unavailable"))?;
    let current = keywords(
        base.value
            .as_str()
            .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
            .unwrap_or_default(),
    );
    let known = current
        .iter()
        .map(|term| term.to_lowercase())
        .collect::<HashSet<_>>();
    let added = keywords(terms)
        .into_iter()
        .filter(|term| !known.contains(&term.to_lowercase()))
        .collect::<Vec<_>>();
    if !added.is_empty() {
        let all = keywords(current.into_iter().chain(added.iter().cloned()));
        crate::product::settings::save(runtime, KEY.into(), base, json!(all))?
            .receive()
            .await?;
    }
    Ok(added)
}

/// Applies the correction. With `review`, the user first approves a before and after view of
/// every change.
pub async fn apply(
    runtime: &RuntimeHandle,
    request: Request,
    review: Option<Review<'_>>,
) -> Result<Value> {
    let Some(session) = request.session else {
        return Ok(
            json!({"status": "error", "message": "No active session selected. Provide sessionId explicitly when calling apply_session_correction."}),
        );
    };
    let new = request.new_text.trim().to_owned();
    if new.is_empty() {
        return Ok(
            json!({"status": "error", "message": "Replacement text cannot be blank.", "sessionId": session}),
        );
    }
    let old = request.old_text;
    let summary_id = request.summary.or_else(|| {
        (!request.explicit_session)
            .then_some(request.active_summary)
            .flatten()
    });
    let title_row = rows(
        runtime,
        "SELECT title FROM sessions WHERE id = ? AND deleted_at IS NULL",
        vec![json!(session)],
    )
    .await?;
    let Some(title_row) = title_row.first() else {
        return Ok(
            json!({"status": "error", "message": "The target session could not be loaded.", "sessionId": session}),
        );
    };
    let title = text(title_row, "title");
    let summaries = rows(
        runtime,
        "SELECT id, title, body, body_format FROM session_documents WHERE session_id = ? AND kind IN ('summary', 'template_output') AND deleted_at IS NULL ORDER BY sort_order, id",
        vec![json!(session)],
    )
    .await?;
    let transcripts = rows(
        runtime,
        "SELECT id, words_json, speaker_hints_json, memo FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY created_at, id",
        vec![json!(session)],
    )
    .await?;
    let target = request.target.as_str();
    let mut edit_summary = matches!(target, "summary" | "summary_and_transcript");
    let edit_transcript = matches!(target, "transcript" | "summary_and_transcript");
    if edit_summary
        && let Some(id) = &summary_id
        && !summaries.iter().any(|row| row["id"] == id.as_str())
    {
        if target == "summary" {
            return Ok(
                json!({"status": "error", "message": "The requested summary does not belong to the target session.", "sessionId": session}),
            );
        }
        edit_summary = false;
    }

    let mut summary_changes = Vec::new();
    let mut summary_updates = Vec::new();
    let mut sections = Vec::new();
    if edit_summary {
        for row in &summaries {
            if summary_id
                .as_ref()
                .is_some_and(|id| row["id"] != id.as_str())
            {
                continue;
            }
            let current =
                markdown(&text(row, "body"), &text(row, "body_format")).unwrap_or_default();
            let (replaced, count) = replace_exact(&current, &old, &new);
            if count == 0 {
                continue;
            }
            let next = anlg_tiptap::md_to_tiptap_json(&replaced)
                .map_err(failure)?
                .to_string();
            summary_updates.push((
                text(row, "id"),
                text(row, "body"),
                text(row, "body_format"),
                next,
            ));
            let summary_title = Some(text(row, "title").trim().to_owned())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Summary".into());
            sections.push((
                format!("## {summary_title}\n\n{current}"),
                format!("## {summary_title}\n\n{replaced}"),
            ));
            summary_changes.push(json!({
                "enhancedNoteId": row["id"],
                "title": summary_title,
                "replacements": count,
            }));
        }
    }
    let mut transcript_changes = Vec::new();
    let mut transcript_updates = Vec::new();
    if edit_transcript && !replacement_tokens(&new).is_empty() {
        for row in &transcripts {
            let words_json = text(row, "words_json");
            let speaker_hints_json = text(row, "speaker_hints_json");
            let memo = text(row, "memo");
            let words = serde_json::from_str::<Vec<Value>>(&words_json).unwrap_or_default();
            let (next_words, word_count, replaced_spans) = replace_words(
                &words,
                &old,
                &new,
                referenced_hint_word_ids(&speaker_hints_json),
            );
            let (next_memo, memo_count) = replace_text(&memo, &old, &new);
            if word_count == 0 && memo_count == 0 {
                continue;
            }
            if !words.is_empty() && !memo.is_empty() && (word_count == 0 || memo_count == 0) {
                continue;
            }
            let next_speaker_hints_json = if word_count > 0 && !replaced_spans.is_empty() {
                reconcile_speaker_hints(&speaker_hints_json, &words, &replaced_spans)?
            } else {
                speaker_hints_json.clone()
            };
            transcript_updates.push(TranscriptUpdate {
                id: text(row, "id"),
                words: words_json.clone(),
                speaker_hints: speaker_hints_json,
                memo: memo.clone(),
                next_words: if word_count > 0 {
                    serde_json::to_string(&next_words).map_err(failure)?
                } else {
                    words_json
                },
                next_speaker_hints: next_speaker_hints_json,
                next_memo: if memo_count > 0 { next_memo } else { memo },
            });
            transcript_changes.push(json!({
                "transcriptId": row["id"],
                "wordReplacements": word_count,
                "memoReplacements": memo_count,
            }));
        }
    }
    let title_change = edit_summary
        .then(|| replace_exact(&title, &old, &new))
        .filter(|(next, count)| *count > 0 && *next != title);

    if summary_changes.is_empty() && transcript_changes.is_empty() && title_change.is_none() {
        return Ok(json!({
            "status": "not_found",
            "message": "No exact match found. Read the note and call apply_session_correction with the exact current text.",
            "sessionId": session,
        }));
    }

    if let Some(review) = review {
        if let Some((next, _)) = &title_change {
            sections.insert(0, (format!("Title: {title}"), format!("Title: {next}")));
        }
        if !transcript_changes.is_empty() {
            let stored = if transcript_updates
                .iter()
                .any(|update| update.words != update.next_words)
            {
                replacement_tokens(&new).join(" ")
            } else {
                new.clone()
            };
            sections.push((
                format!("Transcript: {old}"),
                format!("Transcript: {stored}"),
            ));
        }
        let terms = keywords(request.dictionary_terms.clone());
        if !terms.is_empty() {
            sections.push((String::new(), format!("Dictionary: {}", terms.join(", "))));
        }
        let (current, proposed): (Vec<_>, Vec<_>) = sections.into_iter().unzip();
        let join = |parts: Vec<String>| {
            parts
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        if !review
            .approve(&session, join(current), join(proposed))
            .await?
        {
            return Ok(json!({"status": "declined", "sessionId": session}));
        }
    }

    let write_session = session.clone();
    let next_title = title_change.as_ref().map(|(next, _)| next.clone());
    let committed = runtime
        .submit(move |services| async move {
            let now = chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let mut affected = Vec::new();
            if let Some(next) = &next_title {
                affected.push(
                    anlg_db_app::update_session_title(
                        &mut transaction,
                        &write_session,
                        &title,
                        next,
                        &now,
                    )
                    .await
                    .map_err(failure)?,
                );
            }
            for (id, body, format, next) in &summary_updates {
                affected.push(
                    anlg_db_app::update_summary_document(
                        &mut transaction,
                        anlg_db_app::SessionDocumentBodyUpdate {
                            id,
                            session_id: &write_session,
                            current_body: body,
                            current_body_format: format,
                            next_body: next,
                            updated_at: &now,
                        },
                    )
                    .await
                    .map_err(failure)?,
                );
            }
            for update in &transcript_updates {
                affected.push(
                    anlg_db_app::update_session_transcript(
                        &mut transaction,
                        anlg_db_app::TranscriptContentUpdate {
                            id: &update.id,
                            session_id: &write_session,
                            current_words_json: &update.words,
                            current_speaker_hints_json: &update.speaker_hints,
                            current_memo: &update.memo,
                            next_words_json: &update.next_words,
                            next_speaker_hints_json: &update.next_speaker_hints,
                            next_memo: &update.next_memo,
                            updated_at: &now,
                        },
                    )
                    .await
                    .map_err(failure)?,
                );
            }
            if affected.iter().any(|rows| *rows != 1) {
                transaction.rollback().await.map_err(failure)?;
                return Err(failure(
                    "The note changed before the correction was committed.",
                ));
            }
            transaction.commit().await.map_err(failure)
        })?
        .receive()
        .await;
    if committed.is_err() {
        return Ok(json!({
            "status": "error",
            "message": "The note changed before the correction could be committed. Read the note and retry.",
            "sessionId": session,
        }));
    }

    let (added, dictionary_failed) = match save_terms(runtime, request.dictionary_terms).await {
        Ok(added) => (added, false),
        Err(_) => (Vec::new(), true),
    };
    let mut missing = Vec::new();
    if edit_summary && summary_changes.is_empty() && title_change.is_none() {
        missing.push("summary");
    }
    if edit_transcript && transcript_changes.is_empty() {
        missing.push("transcript");
    }
    let mut messages = Vec::new();
    if !missing.is_empty() {
        messages.push(format!(
            "Applied correction where matched, but no matching {} text was found.",
            missing.join(" or ")
        ));
    }
    if dictionary_failed {
        messages.push(
            "The correction was applied, but dictionary terms could not be saved.".to_owned(),
        );
    }
    let mut result = json!({
        "status": if missing.is_empty() { "applied" } else { "partial" },
        "sessionId": session,
        "summaryChanges": summary_changes,
        "transcriptChanges": transcript_changes,
        "titleChange": title_change.map(|(next, count)| json!({"replacements": count, "nextTitle": next})),
        "dictionaryChanges": {"addedTerms": added},
    });
    if !messages.is_empty() {
        result["message"] = json!(messages.join(" "));
    }
    Ok(result)
}

fn note_has_content(markdown: &str) -> bool {
    let trimmed = markdown.trim();
    !trimmed.is_empty() && trimmed != "&nbsp;"
}

/// What a move does, read from both meetings: the target note before and after, as the review
/// shows it, and what the move transaction writes.
struct MovePlan {
    current: String,
    proposed: String,
    source_title: String,
    target_title: String,
    source_notes: bool,
    next_note: Option<String>,
    source_note_id: Option<String>,
    target_note_id: Option<String>,
}

/// Reads both meetings and checks that the move can run, or returns the tool's result saying
/// why not.
async fn plan_move(
    runtime: &RuntimeHandle,
    source: &str,
    target: &str,
) -> Result<std::result::Result<MovePlan, Value>> {
    let ids = json!({"sourceMeetingId": source, "targetMeetingId": target});
    let error = |message: &str| {
        let mut value = ids.clone();
        value["status"] = json!("error");
        value["message"] = json!(message);
        Ok(Err(value))
    };
    if source.is_empty() || target.is_empty() {
        return error("Both the source and target meetings are required.");
    }
    if source == target {
        return error("Choose two different meetings.");
    }
    let load = |id: &str| {
        let id = id.to_owned();
        async move { super::tools::load_meeting(runtime, &id, &CancellationToken::new()).await }
    };
    let Some(source_meeting) = load(source).await? else {
        return error("The source meeting could not be loaded.");
    };
    let Some(target_meeting) = load(target).await? else {
        return error("The target meeting could not be loaded.");
    };
    let counts = rows(
        runtime,
        "SELECT (SELECT COUNT(*) FROM transcripts WHERE session_id = ?1 AND deleted_at IS NULL) AS source_transcripts, (SELECT COUNT(*) FROM transcripts WHERE session_id = ?2 AND deleted_at IS NULL) AS target_transcripts, (SELECT COUNT(*) FROM action_items WHERE session_id = ?1 AND deleted_at IS NULL) AS action_items, EXISTS (SELECT 1 FROM session_attachments WHERE session_id = ?1 AND id = 'session-audio:' || ?1 AND deleted_at IS NULL) AS source_audio, EXISTS (SELECT 1 FROM session_attachments WHERE session_id = ?2 AND id = 'session-audio:' || ?2 AND deleted_at IS NULL) AS target_audio",
        vec![json!(source), json!(target)],
    )
    .await?;
    let count = |key: &str| {
        counts
            .first()
            .and_then(|row| row[key].as_i64())
            .unwrap_or(0)
    };
    let source_markdown = source_meeting
        .note
        .as_ref()
        .map(|note| note.markdown.clone())
        .unwrap_or_default();
    let source_notes = note_has_content(&source_markdown);
    let anything = count("source_audio") > 0
        || count("source_transcripts") > 0
        || !source_meeting.summaries.is_empty()
        || source_notes
        || count("action_items") > 0;
    if !anything {
        let mut value = ids.clone();
        value["status"] = json!("nothing_to_move");
        value["message"] =
            json!("The source meeting has no recording, transcript, or notes to move.");
        return Ok(Err(value));
    }
    if count("target_audio") > 0 || count("target_transcripts") > 0 {
        return error(
            "The target meeting already has a recording or transcript. Move into an empty meeting, or delete the existing recording first.",
        );
    }
    if count("source_audio") > 0 {
        return error("Moving a recording file is not supported in this build yet.");
    }
    let target_markdown = target_meeting
        .note
        .as_ref()
        .map(|note| note.markdown.clone())
        .unwrap_or_default();
    let merged = source_notes.then(|| {
        if note_has_content(&target_markdown) {
            format!("{}\n\n{}", target_markdown.trim(), source_markdown.trim())
        } else {
            source_markdown.trim().to_owned()
        }
    });
    let next_note = merged
        .as_deref()
        .map(|merged| anlg_tiptap::md_to_tiptap_json(merged).map(|doc| doc.to_string()))
        .transpose()
        .map_err(failure)?;
    let current = target_markdown.trim().to_owned();
    let moved = format!(
        "Moved from “{}”, which is left empty: {} summaries, {} transcripts, {} action items",
        source_meeting.title,
        source_meeting.summaries.len(),
        count("source_transcripts"),
        count("action_items"),
    );
    let proposed = match &merged {
        Some(merged) => format!("{merged}\n\n{moved}"),
        None if current.is_empty() => moved,
        None => format!("{current}\n\n{moved}"),
    };
    Ok(Ok(MovePlan {
        current,
        proposed,
        source_title: source_meeting.title,
        target_title: target_meeting.title,
        source_notes,
        next_note,
        source_note_id: source_meeting.note.map(|note| note.id),
        target_note_id: target_meeting.note.map(|note| note.id),
    }))
}

/// Shipping's `moveSessionContents`, for meetings without a recording file: transcripts,
/// summaries, notes and action items move onto an empty target meeting once the user approves
/// the target's before and after view, and only if both meetings still match that view.
pub async fn move_contents(
    runtime: &RuntimeHandle,
    source: String,
    target: String,
    review: Review<'_>,
) -> Result<Value> {
    let reviewed = match plan_move(runtime, &source, &target).await? {
        Ok(plan) => plan,
        Err(result) => return Ok(result),
    };
    let mut result = json!({"sourceMeetingId": source, "targetMeetingId": target});
    if !review
        .approve(&target, reviewed.current.clone(), reviewed.proposed.clone())
        .await?
    {
        result["status"] = json!("declined");
        return Ok(result);
    }
    let plan = match plan_move(runtime, &source, &target).await? {
        Ok(plan) => plan,
        Err(result) => return Ok(result),
    };
    if (&plan.current, &plan.proposed) != (&reviewed.current, &reviewed.proposed) {
        result["status"] = json!("error");
        result["message"] = json!(
            "The meetings changed while the move waited for review, so nothing was moved. Read them again before asking to move."
        );
        return Ok(result);
    }
    let empty_note = anlg_tiptap::md_to_tiptap_json("")
        .map_err(failure)?
        .to_string();
    let (from, to) = (source.clone(), target.clone());
    let MovePlan {
        source_title,
        target_title,
        source_notes,
        next_note,
        source_note_id,
        target_note_id,
        ..
    } = plan;
    let moved = runtime
        .submit(move |services| async move {
            let now = chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            let (source_audio, target_audio) = (
                format!("session-audio:{from}"),
                format!("session-audio:{to}"),
            );
            let request = anlg_db_app::SessionAudioMove {
                source_session_id: &from,
                target_session_id: &to,
                rewrite_audio_ids: false,
                source_audio_id: &source_audio,
                target_audio_id: &target_audio,
                now: &now,
            };
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let transcripts = anlg_db_app::move_session_transcripts(&mut transaction, &request)
                .await
                .map_err(failure)?;
            let summaries =
                anlg_db_app::move_session_summary_documents(&mut transaction, &from, &to, &now)
                    .await
                    .map_err(failure)?;
            let action_items =
                anlg_db_app::move_session_action_items(&mut transaction, &from, &to, &now)
                    .await
                    .map_err(failure)?;
            anlg_db_app::move_session_voiceprint_exemplars(&mut transaction, &request)
                .await
                .map_err(failure)?;
            anlg_db_app::move_session_voiceprint_candidates(&mut transaction, &request)
                .await
                .map_err(failure)?;
            if let Some(next) = &next_note {
                let (Some(target_note), Some(source_note)) = (&target_note_id, &source_note_id)
                else {
                    transaction.rollback().await.map_err(failure)?;
                    return Err(failure("The target meeting has no note to merge into."));
                };
                let target_rows = anlg_db_app::rewrite_session_note_body(
                    &mut transaction,
                    target_note,
                    &to,
                    next,
                    &now,
                )
                .await
                .map_err(failure)?;
                let source_rows = anlg_db_app::rewrite_session_note_body(
                    &mut transaction,
                    source_note,
                    &from,
                    &empty_note,
                    &now,
                )
                .await
                .map_err(failure)?;
                if target_rows != 1 || source_rows != 1 {
                    transaction.rollback().await.map_err(failure)?;
                    return Err(failure("The notes changed while moving."));
                }
            }
            transaction.commit().await.map_err(failure)?;
            Ok((transcripts, summaries, action_items))
        })?
        .receive()
        .await;
    match moved {
        Ok((transcripts, summaries, action_items)) => Ok(json!({
            "status": "moved",
            "sourceMeetingId": source,
            "targetMeetingId": target,
            "sourceTitle": source_title,
            "targetTitle": target_title,
            "moved": {
                "recording": false,
                "transcripts": transcripts,
                "summaries": summaries,
                "notes": source_notes,
                "actionItems": action_items,
            },
        })),
        Err(failure) => {
            result["status"] = json!("error");
            result["message"] = json!(failure.to_string());
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{
        ai::{MeetingTool, ToolContext},
        tools::{Approvals, PendingEdit},
    };

    async fn sql(runtime: &RuntimeHandle, sql: &'static str) {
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
            .unwrap();
    }

    #[tokio::test]
    async fn chat_on_one_note_cannot_change_another_shared_note() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("correction.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('open', 'Open'), ('shared', 'Shared'), ('other', 'Other')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body) VALUES ('summary', 'shared', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Budget approved"}]}]}')"#).await;
        sql(&runtime, r#"INSERT INTO shared_session_cache (share_id, viewer_user_id, workspace_id, session_id, content_revision, title, body_json, attachments_json, capability, manage_access, access_version, web_editable, published_at) VALUES ('share', 'owner', 'workspace', 'shared', 1, 'Shared', '{"type":"doc","content":[{"type":"paragraph"}]}', '[]', 'editor', 1, 1, 0, '2026-12-01T00:00:00Z')"#).await;
        let execute = crate::meeting::tools::executor(runtime.clone(), Default::default(), None);
        let open = || ToolContext {
            session: Some("open".into()),
            ..Default::default()
        };

        let corrected = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: Some("shared".into()),
                target: Some("summary".into()),
                enhanced_note_id: None,
                old_text: "Budget approved".into(),
                new_text: "Budget approved. Copied text".into(),
                dictionary_terms: Vec::new(),
            },
            open(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(corrected["status"], "error", "{corrected}");
        let moved = execute(
            MeetingTool::MoveMeetingContents {
                source_meeting_id: Some("other".into()),
                target_meeting_id: "shared".into(),
            },
            open(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(moved["status"], "error", "{moved}");
        assert_eq!(moved["message"], SHARED_NOTE);

        let body = rows(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'summary'",
            vec![],
        )
        .await
        .unwrap();
        assert!(!text(&body[0], "body").contains("Copied text"));
        runtime.shutdown().await.unwrap();
    }

    async fn pending(approvals: &Approvals, call: &str) -> PendingEdit {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !approvals.is_pending(call) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{call} was never sent for review"));
        approvals.get(call).unwrap()
    }

    async fn summary(runtime: &RuntimeHandle) -> (String, String) {
        let row = rows(
            runtime,
            "SELECT session_id, body FROM session_documents WHERE id = 'summary'",
            vec![],
        )
        .await
        .unwrap();
        (text(&row[0], "session_id"), text(&row[0], "body"))
    }

    #[tokio::test]
    async fn chat_changes_to_another_note_wait_for_the_users_approval() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("correction.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('open', 'Open'), ('other', 'Other'), ('empty', 'Empty')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, title, body) VALUES ('open-summary', 'open', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Kickoff approved"}]}]}'), ('summary', 'other', 'summary', 'Summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Budget approved"}]}]}'), ('other', 'other', 'note', '', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Agenda"}]}]}'), ('empty', 'empty', 'note', '', '{"type":"doc","content":[{"type":"paragraph"}]}')"#).await;
        let approvals = Approvals::default();
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None);
        let opened = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let context = |call: &str| {
            let opened = opened.clone();
            ToolContext {
                call_id: call.into(),
                session: Some("open".into()),
                review: Some(std::sync::Arc::new(move |id| {
                    opened.lock().unwrap().push(id.to_string());
                    true
                })),
                ..Default::default()
            }
        };
        let correct =
            |session: Option<&str>, old: &str, new: &str| MeetingTool::ApplySessionCorrection {
                session_id: session.map(Into::into),
                target: Some("summary".into()),
                enhanced_note_id: None,
                old_text: old.into(),
                new_text: new.into(),
                dictionary_terms: vec!["Acme".into()],
            };
        let move_other = || MeetingTool::MoveMeetingContents {
            source_meeting_id: Some("other".into()),
            target_meeting_id: "empty".into(),
        };

        let open = execute(
            correct(None, "Kickoff approved", "Kickoff moved"),
            context("call-open"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(open["status"], "applied", "{open}");
        assert!(opened.lock().unwrap().is_empty());

        let declined = tokio::spawn(execute(
            correct(Some("other"), "Budget approved", "Budget rejected"),
            context("call-decline"),
            CancellationToken::new(),
        ));
        let edit = pending(&approvals, "call-decline").await;
        assert_eq!(edit.session_id.as_ref(), "other");
        assert!(edit.current.contains("Budget approved"), "{}", edit.current);
        assert!(
            edit.proposed.contains("Budget rejected"),
            "{}",
            edit.proposed
        );
        assert!(
            edit.proposed.contains("Dictionary: Acme"),
            "{}",
            edit.proposed
        );
        assert!(summary(&runtime).await.1.contains("Budget approved"));
        assert!(approvals.resolve("call-decline", false));
        assert_eq!(declined.await.unwrap().unwrap()["status"], "declined");
        assert!(summary(&runtime).await.1.contains("Budget approved"));

        let unopened = execute(
            correct(Some("other"), "Budget approved", "Budget rejected"),
            ToolContext {
                call_id: "call-unopened".into(),
                session: Some("open".into()),
                review: Some(std::sync::Arc::new(|_| false)),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(unopened["status"], "declined", "{unopened}");
        assert!(!approvals.is_pending("call-unopened"));
        assert!(summary(&runtime).await.1.contains("Budget approved"));

        let applied = tokio::spawn(execute(
            correct(Some("other"), "Budget approved", "Budget rejected"),
            context("call-apply"),
            CancellationToken::new(),
        ));
        pending(&approvals, "call-apply").await;
        assert!(approvals.resolve("call-apply", true));
        assert_eq!(applied.await.unwrap().unwrap()["status"], "applied");
        assert!(summary(&runtime).await.1.contains("Budget rejected"));

        let declined = tokio::spawn(execute(
            move_other(),
            context("call-move-decline"),
            CancellationToken::new(),
        ));
        let edit = pending(&approvals, "call-move-decline").await;
        assert_eq!(edit.session_id.as_ref(), "empty");
        assert!(
            edit.proposed.contains("Moved from “Other”"),
            "{}",
            edit.proposed
        );
        assert_eq!(summary(&runtime).await.0, "other");
        assert!(approvals.resolve("call-move-decline", false));
        assert_eq!(declined.await.unwrap().unwrap()["status"], "declined");
        assert_eq!(summary(&runtime).await.0, "other");

        let stale = tokio::spawn(execute(
            move_other(),
            context("call-move-stale"),
            CancellationToken::new(),
        ));
        pending(&approvals, "call-move-stale").await;
        sql(&runtime, r#"UPDATE session_documents SET body = '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Agenda, edited during review"}]}]}' WHERE id = 'other'"#).await;
        assert!(approvals.resolve("call-move-stale", true));
        let stale = stale.await.unwrap().unwrap();
        assert_eq!(stale["status"], "error", "{stale}");
        assert_eq!(summary(&runtime).await.0, "other");

        let moved = tokio::spawn(execute(
            move_other(),
            context("call-move"),
            CancellationToken::new(),
        ));
        pending(&approvals, "call-move").await;
        assert!(approvals.resolve("call-move", true));
        assert_eq!(moved.await.unwrap().unwrap()["status"], "moved");
        assert_eq!(summary(&runtime).await.0, "empty");

        assert_eq!(
            *opened.lock().unwrap(),
            [
                "call-decline",
                "call-apply",
                "call-move-decline",
                "call-move-stale",
                "call-move"
            ]
        );
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn corrections_match_whole_words_then_loose_phrases_like_shipping() {
        assert_eq!(
            replace_bounded("Ask anna and Annabel", "Anna", "Ana"),
            ("Ask Ana and Annabel".into(), 1)
        );
        assert_eq!(
            replace_text("We met JON, snow today", "jon snow", "Jon Stark"),
            ("We met Jon Stark today".into(), 1)
        );
        let words = vec![
            json!({"id": "w1", "text": "Open", "start_ms": 0, "end_ms": 100}),
            json!({"id": "w2", "text": "A.I.,", "start_ms": 100, "end_ms": 200}),
            json!({"id": "w3", "text": "rocks", "start_ms": 200, "end_ms": 300}),
        ];
        let (next, count, _) = replace_words(&words, "open ai", "OpenAI", []);
        assert_eq!(count, 1);
        assert_eq!(next[0]["text"], "OpenAI");
        assert_eq!(next[0]["end_ms"], 200);
        assert_eq!(next[1]["text"], "rocks");
        // A hyphenated name is one token, as in shipping's pattern.
        assert_eq!(replace_loose("Jon-Snow", "jon snow", "x").1, 0);
        assert_eq!(
            keywords(["  Anarlog ".into(), "anarlog".into(), "x".into()]),
            vec!["Anarlog".to_owned()]
        );
    }

    #[tokio::test]
    async fn transcript_correction_keeps_speaker_hints_aligned_and_exportable() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("correction-hints.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Weekly Sync')",
        )
        .await;
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('h-sascha', 'Sascha'), ('h-bob', 'Bob')",
        )
        .await;
        let words = json!([
            {"id": "w0", "text": "I", "start_ms": 0, "end_ms": 100, "channel": 1},
            {"id": "w1", "text": "run", "start_ms": 100, "end_ms": 200, "channel": 1},
            {"id": "w2", "text": "care", "start_ms": 200, "end_ms": 300, "channel": 1},
            {"id": "w3", "text": "at", "start_ms": 300, "end_ms": 400, "channel": 1},
            {"id": "w4", "text": "open", "start_ms": 500, "end_ms": 600, "channel": 1},
            {"id": "w5", "text": "ai", "start_ms": 600, "end_ms": 700, "channel": 1},
        ]);
        let hints = json!([
            {"id": "w0:provider_speaker_index", "word_id": "w0", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 2}).to_string()},
            {"id": "w1:provider_speaker_index", "word_id": "w1", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 2}).to_string()},
            {"id": "w2:provider_speaker_index", "word_id": "w2", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 2}).to_string()},
            {"id": "w3:provider_speaker_index", "word_id": "w3", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 2}).to_string()},
            {"id": "w4:provider_speaker_index", "word_id": "w4", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 3}).to_string()},
            {"id": "w5:provider_speaker_index", "word_id": "w5", "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": 3}).to_string()},
            {"id": "assign-sascha", "word_id": "w2", "type": "user_speaker_assignment", "value": json!({"human_id": "h-sascha"}).to_string()},
            {"id": "w5:user_speaker_assignment:segment", "word_id": "w5", "type": "user_speaker_assignment", "value": json!({"human_id": "h-bob", "scope": "segment", "word_ids": ["w4", "w5"]}).to_string()},
        ]);
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO transcripts (id, session_id, started_at_ms, words_json, speaker_hints_json) VALUES ('t', 's', 0, ?, ?)".into(),
                        vec![json!(words.to_string()), json!(hints.to_string())],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let execute = crate::meeting::tools::executor(runtime.clone(), Default::default(), None);
        let context = || ToolContext {
            session: Some("s".into()),
            ..Default::default()
        };

        // 1) Multi-word -> multi-word replacement replaces w2 with a :correction: id.
        let first = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: None,
                target: Some("transcript".into()),
                enhanced_note_id: None,
                old_text: "run care".into(),
                new_text: "run CAAIR".into(),
                dictionary_terms: Vec::new(),
            },
            context(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(first["status"], "applied", "{first}");

        // 2) Second correction on the same anchor word must not collide with :correction:1.
        let second = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: None,
                target: Some("transcript".into()),
                enhanced_note_id: None,
                old_text: "run".into(),
                new_text: "lead the".into(),
                dictionary_terms: Vec::new(),
            },
            context(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(second["status"], "applied", "{second}");

        // 3) Multi-word -> single-word replacement drops w5 and re-anchors the segment assignment.
        let third = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: None,
                target: Some("transcript".into()),
                enhanced_note_id: None,
                old_text: "open ai".into(),
                new_text: "OpenAI".into(),
                dictionary_terms: Vec::new(),
            },
            context(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(third["status"], "applied", "{third}");

        // 4) Expanding a segment-assigned word adds the minted :correction: id to word_ids.
        let fourth = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: None,
                target: Some("transcript".into()),
                enhanced_note_id: None,
                old_text: "OpenAI".into(),
                new_text: "Open AI".into(),
                dictionary_terms: Vec::new(),
            },
            context(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(fourth["status"], "applied", "{fourth}");

        let stored = rows(
            &runtime,
            "SELECT words_json, speaker_hints_json FROM transcripts WHERE id = 't'",
            vec![],
        )
        .await
        .unwrap();
        let stored_words_json = text(&stored[0], "words_json");
        let stored_hints_json = text(&stored[0], "speaker_hints_json");
        let stored_words: Vec<Value> = serde_json::from_str(&stored_words_json).unwrap();
        let stored_hints: Vec<Value> = serde_json::from_str(&stored_hints_json).unwrap();
        let word_ids: Vec<&str> = stored_words
            .iter()
            .map(|word| word["id"].as_str().unwrap())
            .collect();
        let unique_word_ids: HashSet<&str> = word_ids.iter().copied().collect();
        assert_eq!(unique_word_ids.len(), word_ids.len(), "{word_ids:?}");
        assert!(!unique_word_ids.contains("w2"));
        assert!(!unique_word_ids.contains("w5"));

        let provider_hint_words: HashSet<&str> = stored_hints
            .iter()
            .filter(|hint| hint["type"] == "provider_speaker_index")
            .map(|hint| hint["word_id"].as_str().unwrap())
            .collect();
        assert_eq!(provider_hint_words, unique_word_ids, "{stored_hints:?}");

        let segment_hint = stored_hints
            .iter()
            .find(|hint| {
                hint["type"] == "user_speaker_assignment"
                    && crate::meeting::model::hint_value(hint).unwrap()["scope"] == "segment"
            })
            .unwrap();
        assert_eq!(segment_hint["word_id"], "w4");
        assert_eq!(
            crate::meeting::model::hint_value(segment_hint).unwrap()["word_ids"],
            json!(["w4", "w4:correction:1"])
        );

        let sascha_hint = stored_hints
            .iter()
            .find(|hint| hint["id"] == "assign-sascha")
            .unwrap();
        assert_eq!(sascha_hint["word_id"], "w1");
        let sascha_value = crate::meeting::model::hint_value(sascha_hint).unwrap();
        assert_eq!(sascha_value["scope"], "speaker");
        assert_eq!(sascha_value["channel"], 1);
        assert_eq!(sascha_value["speaker_index"], 2);

        let meeting =
            crate::product::local::data::snapshot(&runtime, desktop_runtime::SessionId("s".into()))
                .await
                .unwrap();
        let exported = crate::product::local::export::content(
            &meeting,
            &crate::product::local::export::ExportOptions {
                transcript: true,
                ..Default::default()
            },
        )
        .unwrap();
        let items = exported.transcript.unwrap().items;
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].speaker.as_deref(), Some("Sascha"));
        assert_eq!(items[0].text, "I lead the CAAIR at");
        assert_eq!(items[1].speaker.as_deref(), Some("Bob"));
        assert_eq!(items[1].text, "Open AI");

        // CLI / batch_refine rendering agrees on both speakers as well.
        let (norm_words, norm_hints) = anlg_transcript::normalize_stored_transcript(
            "t",
            stored_words,
            anlg_transcript::parse_stored_speaker_hints(&stored_hints_json),
        );
        let render_input =
            anlg_transcript::render_input_from_stored(Some(0), &norm_words, &norm_hints).unwrap();
        let rendered =
            anlg_transcript::render_transcript_segments(anlg_transcript::RenderTranscriptRequest {
                speaker_context: None,
                preview: None,
                transcripts: vec![render_input],
                humans: vec![
                    anlg_transcript::RenderTranscriptHuman {
                        human_id: "h-sascha".into(),
                        name: "Sascha".into(),
                    },
                    anlg_transcript::RenderTranscriptHuman {
                        human_id: "h-bob".into(),
                        name: "Bob".into(),
                    },
                ],
                participant_human_ids: Vec::new(),
                self_human_id: None,
            });
        assert_eq!(rendered.len(), 2, "{rendered:?}");
        assert_eq!(rendered[0].speaker_label, "Sascha");
        assert_eq!(rendered[0].text, "I lead the CAAIR at");
        assert_eq!(rendered[1].speaker_label, "Bob");
        assert_eq!(rendered[1].text, "Open AI");
        runtime.shutdown().await.unwrap();
    }
}
