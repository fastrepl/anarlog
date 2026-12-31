use std::collections::HashSet;

use desktop_runtime::{CancellationToken, MAX_DOCUMENT_BYTES, Result, RuntimeHandle};
use serde_json::{Value, json};

use super::{context::markdown, model::failure, store, tools::Review};
use crate::editor::{document::Document, title::ensure_first_line_title};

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

fn replacement_words<'a>(
    original: &'a [Value],
    tokens: &[&str],
    owners: &[usize],
    removed: &mut HashSet<&'a str>,
    cloned_from: &mut Vec<(String, Vec<String>)>,
) -> Vec<Value> {
    let first = &original[0];
    let last = &original[original.len() - 1];
    let start = first["start_ms"].as_f64();
    let end = last["end_ms"].as_f64().or(start);
    let step = match (start, end) {
        (Some(start), Some(end)) => (end - start).max(0.) / tokens.len().max(1) as f64,
        _ => 0.,
    };
    let mut replacement = Vec::with_capacity(tokens.len());
    for (owner, source) in original.iter().enumerate() {
        let id = source["id"].as_str().filter(|id| !id.is_empty());
        let begin = replacement.len();
        let count = owners[begin..].iter().take_while(|&&i| i == owner).count();
        if count == 0 {
            removed.extend(id);
            continue;
        }
        let previous = comparable(source["text"].as_str().unwrap_or_default());
        let group = &tokens[begin..begin + count];
        let keep = group
            .iter()
            .position(|token| comparable(token) == previous)
            .unwrap_or(0);
        let mut added = Vec::new();
        for (offset, token) in group.iter().enumerate() {
            let index = begin + offset;
            let mut word = source.clone();
            if offset != keep || id.is_none() {
                let new_id = uuid::Uuid::new_v4().to_string();
                word["id"] = json!(new_id);
                added.push(new_id);
            }
            word["text"] = json!(token);
            if let Some(start) = start {
                word["start_ms"] = json!((start + step * index as f64).round() as i64);
                word["end_ms"] = json!((start + step * (index + 1) as f64).round() as i64);
            }
            replacement.push(word);
        }
        if let Some(id) = id
            && !added.is_empty()
        {
            cloned_from.push((id.to_owned(), added));
        }
    }
    replacement
}

fn replace_words(
    words: &[Value],
    hints_json: &mut String,
    old: &str,
    new: &str,
) -> Result<(Vec<Value>, usize)> {
    let target = comparable_tokens(old);
    let tokens = replacement_tokens(new);
    if target.is_empty() || tokens.is_empty() || target.len() > words.len() {
        return Ok((words.to_vec(), 0));
    }
    let text = |word: &Value| word["text"].as_str().unwrap_or_default().to_owned();
    let original = target
        .iter()
        .enumerate()
        .map(|(i, token)| (token.as_str(), i, false))
        .collect::<Vec<_>>();
    let edited = tokens
        .iter()
        .map(|token| comparable(token))
        .collect::<Vec<_>>();
    let owners = store::token_owners(
        &original,
        &edited.iter().map(String::as_str).collect::<Vec<_>>(),
        target.len(),
    );
    let mut next = Vec::new();
    let mut removed = HashSet::new();
    let mut cloned_from = Vec::new();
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
            next.extend(replacement_words(
                &words[index..end],
                &tokens,
                &owners,
                &mut removed,
                &mut cloned_from,
            ));
            index = end;
            count += 1;
            continue;
        }
        next.push(words[index].clone());
        index += 1;
    }
    if !removed.is_empty() || !cloned_from.is_empty() {
        let mut hints = serde_json::from_str(hints_json).map_err(failure)?;
        store::remove_word_hints(
            &mut hints,
            &removed,
            words.iter().filter_map(|word| {
                Some((
                    word["id"].as_str()?,
                    word["channel"].as_i64().unwrap_or(0),
                    word["speaker_index"].as_i64(),
                ))
            }),
        )?;
        store::propagate_split_word_hints(&mut hints, &cloned_from);
        *hints_json = serde_json::to_string(&hints).map_err(failure)?;
    }
    Ok((next, count))
}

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

fn replace_occurrences(node: &mut Value, old: &str, new: &str, chosen: &[usize], seen: &mut usize) {
    if node["type"] == "table" {
        return;
    }
    if let Some(Value::String(text)) = node.get_mut("text") {
        let mut next = String::with_capacity(text.len());
        let mut cursor = 0;
        for (at, _) in text.match_indices(old) {
            if chosen.binary_search(seen).is_ok() {
                next.push_str(&text[cursor..at]);
                next.push_str(new);
                cursor = at + old.len();
            }
            *seen += 1;
        }
        next.push_str(&text[cursor..]);
        *text = next;
    }
    for child in node
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        replace_occurrences(child, old, new, chosen, seen);
    }
}

fn edit_in_place(
    body: &str,
    current: &str,
    replaced: &str,
    old: &str,
    new: &str,
) -> Option<String> {
    let shared: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let document: Value = serde_json::from_str(body).ok()?;
    let markup = |text: &str| {
        text.chars()
            .filter(|c| "*_`[]()".contains(*c))
            .collect::<String>()
    };
    if markup(old) != markup(new)
        && anlg_tiptap::md_to_tiptap_json(current).as_ref() == Ok(&document)
    {
        return None;
    }
    let widen: [fn(char) -> bool; 3] = [|_| true, word_char, |c| !c.is_whitespace()];
    widen.into_iter().find_map(|widen| {
        let start = old[..shared].trim_end_matches(widen).len();
        let tail: usize = old[start..]
            .chars()
            .rev()
            .zip(new[start..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        let kept = old[old.len() - tail..].trim_start_matches(widen).len();
        let from = &old[start..old.len() - kept];
        let to = &new[start..new.len() - kept];
        let plain = json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": to}]}]});
        let split = from.chars().next()?.len_utf8();
        if anlg_tiptap::md_to_tiptap_json(to) != Ok(plain) {
            return None;
        }
        let matches = current
            .match_indices(old)
            .map(|(at, _)| at + start)
            .collect::<Vec<_>>();
        let chosen = current
            .match_indices(from)
            .enumerate()
            .filter(|(_, (at, _))| matches.binary_search(at).is_ok())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let edit = |to: &str, expected: &str| {
            let mut next = document.clone();
            replace_occurrences(&mut next, from, to, &chosen, &mut 0);
            (anlg_tiptap::tiptap_json_to_md(&next).as_deref() == Ok(expected)).then_some(next)
        };
        let marked = format!("{}\u{fdd0}{}", &from[..split], &from[split..]);
        let marked_old = format!("{}{marked}{}", &old[..start], &old[old.len() - kept..]);
        edit(&marked, &current.replace(old, &marked_old))?;
        edit(to, replaced)
            .map(|next| next.to_string())
            .filter(|next| next.len() <= MAX_DOCUMENT_BYTES)
    })
}

fn is_title_block(node: &Value) -> bool {
    matches!(node["type"].as_str(), Some("paragraph" | "heading"))
}

fn is_blank_block(node: &Value) -> bool {
    is_title_block(node)
        && node.as_object().is_some_and(|fields| {
            fields.iter().all(|(name, value)| match name.as_str() {
                "type" => true,
                "content" => value.as_array().is_some_and(Vec::is_empty),
                "attrs" => value.as_object().is_some_and(|attrs| {
                    attrs.iter().all(|(name, value)| {
                        node["type"] == "heading" && name == "level" && value.is_u64()
                    })
                }),
                _ => false,
            })
        })
}

fn repair_title_block(body: String) -> String {
    let opens = |body: &str| Document::parse(body.into()).is_ok();
    if opens(&body) {
        return body;
    }
    let Ok(mut document) = serde_json::from_str::<Value>(&body) else {
        return body;
    };
    if let Some(children) = document
        .pointer_mut("/content/0")
        .filter(|block| is_title_block(block))
        .and_then(|block| block.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        children.retain(|child| !is_blank_block(child));
    }
    let repaired = document.to_string();
    if opens(&repaired) { repaired } else { body }
}

fn opens(body: &str, title: &str) -> bool {
    let titled = ensure_first_line_title(body, title);
    Document::parse(titled.as_deref().unwrap_or(body).into()).is_ok()
}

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
        "SELECT id, content_revision, words_json, speaker_hints_json, memo FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY created_at, id",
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

    let title_change = edit_summary
        .then(|| replace_exact(&title, &old, &new))
        .filter(|(next, count)| *count > 0 && *next != title);
    let next_title = title_change.as_ref().map_or(&title, |(next, _)| next);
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
            let next = match edit_in_place(&text(row, "body"), &current, &replaced, &old, &new)
                .filter(|next| opens(next, next_title))
            {
                Some(next) => repair_title_block(next),
                None => anlg_tiptap::md_to_tiptap_json(&replaced)
                    .map_err(failure)?
                    .to_string(),
            };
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
        for row in transcripts {
            let words_json = text(&row, "words_json");
            let memo = text(&row, "memo");
            let words = serde_json::from_str::<Vec<Value>>(&words_json).unwrap_or_default();
            let mut next_hints = text(&row, "speaker_hints_json");
            let (next_words, word_count) = replace_words(&words, &mut next_hints, &old, &new)?;
            let (next_memo, memo_count) = replace_text(&memo, &old, &new);
            if word_count == 0 && memo_count == 0 {
                continue;
            }
            if !words.is_empty() && !memo.is_empty() && (word_count == 0 || memo_count == 0) {
                continue;
            }
            transcript_changes.push(json!({
                "transcriptId": row["id"],
                "wordReplacements": word_count,
                "memoReplacements": memo_count,
            }));
            transcript_updates.push((
                row,
                if word_count > 0 {
                    serde_json::to_string(&next_words).map_err(failure)?
                } else {
                    words_json
                },
                next_hints,
                if memo_count > 0 { next_memo } else { memo },
            ));
        }
    }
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
                .any(|(row, next_words, _, _)| row["words_json"] != next_words.as_str())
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
            for (row, next_words, next_hints, next_memo) in &transcript_updates {
                affected.push(
                    anlg_db_app::update_session_transcript(
                        &mut transaction,
                        anlg_db_app::TranscriptContentUpdate {
                            id: store::string(row, "id")?,
                            session_id: &write_session,
                            current_revision: store::integer(row, "content_revision")?,
                            current_words_json: store::string(row, "words_json")?,
                            current_hints_json: store::string(row, "speaker_hints_json")?,
                            current_memo: store::string(row, "memo")?,
                            next_words_json: next_words,
                            next_hints_json: next_hints,
                            next_memo,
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

struct MovePlan {
    current: String,
    proposed: String,
    source_title: String,
    target_title: String,
    source_notes: bool,
    next_note: Option<String>,
    source_note: Option<anlg_db_app::SessionDocumentRow>,
    target_note: Option<anlg_db_app::SessionDocumentRow>,
}

impl MovePlan {
    fn stored_notes(&self) -> [Option<(&str, &str, &str)>; 2] {
        [&self.source_note, &self.target_note].map(|note| {
            note.as_ref().map(|note| {
                (
                    note.id.as_str(),
                    note.body.as_str(),
                    note.body_format.as_str(),
                )
            })
        })
    }
}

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
    let load_note = |id: &str| {
        let id = id.to_owned();
        async move {
            runtime
                .read(CancellationToken::new(), move |services| async move {
                    anlg_db_app::get_session_note(services.db.pool(), &id)
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await
        }
    };
    let source_note = load_note(source).await?;
    let target_note = load_note(target).await?;
    let note_markdown = |note: &Option<anlg_db_app::SessionDocumentRow>| {
        note.clone()
            .map(|note| anlg_agent_access::Document::from(note).markdown)
            .unwrap_or_default()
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
    let source_markdown = note_markdown(&source_note);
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
    let target_markdown = note_markdown(&target_note);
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
        source_note,
        target_note,
    }))
}

const MEETINGS_CHANGED: &str = "The meetings changed while the move waited for review, so nothing was moved. Read them again before asking to move.";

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
    if (&plan.current, &plan.proposed) != (&reviewed.current, &reviewed.proposed)
        || plan.next_note.is_some() && plan.stored_notes() != reviewed.stored_notes()
    {
        result["status"] = json!("error");
        result["message"] = json!(MEETINGS_CHANGED);
        return Ok(result);
    }
    let empty_note = json!({"type": "doc", "content": [{"type": "paragraph"}]}).to_string();
    let (from, to) = (source.clone(), target.clone());
    let MovePlan {
        source_title,
        target_title,
        source_notes,
        next_note,
        source_note,
        target_note,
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
                let (Some(target_note), Some(source_note)) = (&target_note, &source_note) else {
                    transaction.rollback().await.map_err(failure)?;
                    return Err(failure("The target meeting has no note to merge into."));
                };
                for (note, next_body) in [(target_note, next), (source_note, &empty_note)] {
                    let rewritten = anlg_db_app::rewrite_session_note_body(
                        &mut transaction,
                        anlg_db_app::SessionDocumentBodyUpdate {
                            id: &note.id,
                            session_id: &note.session_id,
                            current_body: &note.body,
                            current_body_format: &note.body_format,
                            next_body,
                            updated_at: &now,
                        },
                    )
                    .await
                    .map_err(failure)?;
                    if rewritten != 1 {
                        transaction.rollback().await.map_err(failure)?;
                        return Err(failure(MEETINGS_CHANGED));
                    }
                }
            }
            if services.has_unsaved_text(&from) || services.has_unsaved_text(&to) {
                transaction.rollback().await.map_err(failure)?;
                return Err(failure(MEETINGS_CHANGED));
            }
            let expect = |after| {
                if let Some(note) = &target_note {
                    services.expect_move(&to, (&note.updated_at, &note.body), after);
                }
            };
            expect(next_note.as_deref().map(|next| (now.as_str(), next)));
            if let Err(error) = transaction.commit().await {
                expect(None);
                return Err(failure(error));
            }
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

    #[tokio::test]
    async fn deleting_and_correcting_words_preserves_speakers_and_rejects_stale_review() {
        use crate::product::local::{data, export};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("edits.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id) VALUES ('note'), ('other')",
        )
        .await;
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('a', 'Ada'), ('b', 'Ben')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO transcripts (id, session_id, started_at_ms, words_json, speaker_hints_json)
            VALUES ('t', 'note', 0, '[
                {"id":"x","text":"um","channel":1,"start_ms":0,"end_ms":50},
                {"id":"y","text":"Open","channel":1,"start_ms":50,"end_ms":100},
                {"id":"z","text":"AI","channel":1,"start_ms":100,"end_ms":150},
                {"id":"w","text":"yes","channel":1,"start_ms":200,"end_ms":300}
            ]', '[
                {"type":"provider_speaker_index","word_id":"x","value":{"speaker_index":1}},
                {"type":"provider_speaker_index","word_id":"y","value":{"speaker_index":2}},
                {"type":"provider_speaker_index","word_id":"z","value":{"speaker_index":2}},
                {"type":"provider_speaker_index","word_id":"w","value":{"speaker_index":1}},
                {"type":"user_speaker_assignment","word_id":"x","value":{"human_id":"a"}},
                {"type":"user_speaker_assignment","word_id":"x","value":{"human_id":"b","scope":"segment","word_ids":["x","y","z"]}}
            ]')"#).await;
        let store = store::TranscriptStore(runtime.clone());
        let snapshot = || store.snapshot("t".into()).unwrap().receive();
        let first = snapshot().await.unwrap().words.remove(0);
        store
            .edit_word("t".into(), first, None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        let approvals = Approvals::default();
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None);
        let correct = |session: &str, old: &str, new: &str| {
            execute(
                MeetingTool::ApplySessionCorrection {
                    session_id: Some("note".into()),
                    target: Some("transcript".into()),
                    enhanced_note_id: None,
                    old_text: old.into(),
                    new_text: new.into(),
                    dictionary_terms: vec![],
                },
                ToolContext {
                    session: Some(session.into()),
                    call_id: "edit".into(),
                    review: Some(std::sync::Arc::new(|_| true)),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
        };
        let stale = tokio::spawn(correct("other", "Open AI", "wrong"));
        pending(&approvals, "edit").await;
        sql(
            &runtime,
            "UPDATE transcripts SET content_revision = content_revision + 1",
        )
        .await;
        assert!(approvals.resolve("edit", true));
        assert_eq!(stale.await.unwrap().unwrap()["status"], "error");
        sql(
            &runtime,
            "INSERT INTO transcript_live_state (transcript_id, next_sequence) VALUES ('t', 1)",
        )
        .await;
        sql(
            &runtime,
            "INSERT INTO transcript_live_deltas (id, transcript_id) VALUES ('new', 't')",
        )
        .await;
        assert_eq!(
            correct("note", "Open AI", "wrong").await.unwrap()["status"],
            "error"
        );
        store.fold("t".into()).unwrap().receive().await.unwrap();
        for (old, new) in [
            ("Open AI", "OpenAI"),
            ("OpenAI", "Open AI"),
            ("Open", "Open source"),
        ] {
            assert_eq!(
                correct("note", old, new).await.unwrap()["status"],
                "applied"
            );
        }
        let saved = snapshot().await.unwrap();
        assert_eq!(saved.revision, 6);
        let ids: HashSet<_> = saved.words.iter().map(|word| word.id.as_str()).collect();
        assert_eq!(ids.len(), 4);
        assert!(
            saved
                .hints
                .iter()
                .all(|hint| ids.contains(hint["word_id"].as_str().unwrap()))
        );
        let input = saved.render_input().unwrap();
        assert!(
            input.words[..3]
                .iter()
                .all(|word| word.speaker_index == Some(2))
        );
        assert_eq!(
            input.assignments[1].scope,
            anlg_transcript::IdentityScope::Words {
                word_ids: saved.words[..3]
                    .iter()
                    .map(|word| word.id.clone())
                    .collect()
            }
        );
        let meeting = data::snapshot(&runtime, desktop_runtime::SessionId("note".into()))
            .await
            .unwrap();
        let items = export::content(
            &meeting,
            &export::ExportOptions {
                transcript: true,
                ..Default::default()
            },
            &mut Vec::new(),
        )
        .unwrap()
        .transcript
        .unwrap()
        .items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].speaker.as_deref(), Some("Ben"));
        assert_eq!(items[1].speaker.as_deref(), Some("Ada"));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_moved_note_leaves_a_blank_memo_that_still_opens() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("move.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('from', 'From'), ('to', 'To')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body)
            SELECT value, value, 'note', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Agenda"}]}]}'
            FROM json_each('["from","to"]')"#).await;
        let approvals = Approvals::default();
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None);
        let moved = tokio::spawn(execute(
            MeetingTool::MoveMeetingContents {
                source_meeting_id: Some("from".into()),
                target_meeting_id: "to".into(),
            },
            ToolContext {
                call_id: "move".into(),
                review: Some(std::sync::Arc::new(|_| true)),
                ..Default::default()
            },
            CancellationToken::new(),
        ));
        pending(&approvals, "move").await;
        approvals.resolve("move", true);
        assert_eq!(moved.await.unwrap().unwrap()["status"], "moved");
        let left = rows(
            &runtime,
            "SELECT body, body_format FROM session_documents WHERE id = 'from'",
            vec![],
        )
        .await
        .unwrap();
        let (body, format) = (text(&left[0], "body"), text(&left[0], "body_format"));
        assert!(!desktop_runtime::has_note_body_content(&body, &format));
        crate::editor::EditorPane::stored_document(body.into(), &format).unwrap();
        runtime.shutdown().await.unwrap();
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

    async fn correct(runtime: &RuntimeHandle, old: &str, new: &str) -> Value {
        let execute = crate::meeting::tools::executor(runtime.clone(), Default::default(), None);
        let mut result = execute(
            MeetingTool::ApplySessionCorrection {
                session_id: None,
                target: Some("summary".into()),
                enhanced_note_id: None,
                old_text: old.into(),
                new_text: new.into(),
                dictionary_terms: vec![],
            },
            ToolContext {
                session: Some("open".into()),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["status"], "applied", "{result}");
        result["summaryChanges"][0]["replacements"].take()
    }

    #[tokio::test]
    async fn correcting_a_summary_changes_only_the_matching_text() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("in-place.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(&runtime, "INSERT INTO sessions (id) VALUES ('open')").await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body) VALUES ('summary', 'open', 'summary', '{"type":"doc","content":[
            {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Plan"}]},
            {"type":"paragraph","content":[{"type":"text","text":"Budget:","marks":[{"type":"bold"}]},{"type":"text","text":" 10k, was 10k"}]},
            {"type":"image","attrs":{"src":"https://example.invalid/a.png","alt":"a","attachmentId":"image"}},
            {"type":"paragraph","content":[{"type":"text","text":"Read this!"},{"type":"text","text":"site","marks":[{"type":"link","attrs":{"href":"https://example.invalid/a_b"}}]},{"type":"text","text":" <c> "},{"type":"text","text":"now","marks":[{"type":"highlight"}]}]},
            {"type":"table","content":[{"type":"tableRow","content":[{"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"10k"}]}]}]}]},
            {"type":"fileAttachment","attrs":{"name":"agenda.pdf","attachmentId":"file"}},
            {"type":"taskList","content":[{"type":"taskItem","attrs":{"taskId":"task","status":"in_progress"},"content":[{"type":"paragraph","content":[{"type":"text","text":"Budget: 10k"}]}]}]}
        ]}')"#).await;
        let mut expected: Value = serde_json::from_str(&summary(&runtime).await.1).unwrap();
        for (old, new, count, path, text) in [
            (
                "**Budget:** 10k",
                "**Budget:** 12k",
                1,
                "/content/1/content/1/text",
                " 12k, was 10k",
            ),
            (
                "Budget: 10k",
                "Budget: 12k",
                1,
                "/content/6/content/0/content/0/content/0/text",
                "Budget: 12k",
            ),
        ] {
            assert_eq!(correct(&runtime, old, new).await, count);
            *expected.pointer_mut(path).unwrap() = json!(text);
            let stored: Value = serde_json::from_str(&summary(&runtime).await.1).unwrap();
            assert_eq!(stored, expected);
        }
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn correcting_a_summary_that_cannot_be_opened_still_repairs_it() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("repair.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('open', 'Plan 10k')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body) VALUES ('summary', 'open', 'summary', '{"type":"doc","content":[{"type":"text","text":"Budget is 10k"},{"type":"paragraph","content":[{"type":"text","text":"Last line"}]}]}')"#).await;
        assert!(!opens(&summary(&runtime).await.1, "Plan 10k"));
        assert_eq!(correct(&runtime, "10k", "12k").await, 1);
        let stored = summary(&runtime).await.1;
        assert!(opens(&stored, "Plan 12k"), "{stored}");
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Budget is 12kLast line"}]}]})
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn correcting_a_summary_with_a_damaged_title_line_lets_it_open_under_any_title() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("title-line.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('open', 'Plan 10k')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body) VALUES ('summary', 'open', 'summary', '{"type":"doc","content":[
            {"type":"paragraph","content":[{"type":"text","text":"Plan 10k"},{"type":"paragraph"}]},
            {"type":"fileAttachment","attrs":{"name":"agenda.pdf","attachmentId":"file"}}
        ]}')"#).await;
        assert_eq!(correct(&runtime, "10k", "12k").await, 1);
        let stored = summary(&runtime).await.1;
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Plan 12k"}]},
                {"type": "fileAttachment", "attrs": {"name": "agenda.pdf", "attachmentId": "file"}},
            ]})
        );
        for title in ["Plan 10k", "Plan 12k", "Renamed", ""] {
            assert!(opens(&stored, title), "{title}");
        }
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn repairing_a_title_line_keeps_everything_but_blank_blocks() {
        let body = |kind: &str, child: Value| {
            json!({"type": "doc", "content": [{"type": kind, "content": [child]}]}).to_string()
        };
        for blank in [
            json!({"type": "paragraph", "attrs": {}, "content": []}),
            json!({"type": "heading", "attrs": {"level": 2}}),
        ] {
            assert_eq!(
                serde_json::from_str::<Value>(&repair_title_block(body("heading", blank))).unwrap(),
                json!({"type": "doc", "content": [{"type": "heading", "content": []}]})
            );
        }
        for (kind, kept) in [
            (
                "paragraph",
                json!({"type": "paragraph", "content": [{"type": "text", "text": "Plan"}]}),
            ),
            ("paragraph", json!({"type": "paragraph", "content": "Plan"})),
            ("paragraph", json!({"type": "paragraph", "text": "Plan"})),
            (
                "paragraph",
                json!({"type": "paragraph", "attrs": {"id": "block"}}),
            ),
            (
                "paragraph",
                json!({"type": "heading", "attrs": {"level": 1, "id": "block"}}),
            ),
            (
                "paragraph",
                json!({"type": "image", "attrs": {"attachmentId": "image"}}),
            ),
            ("bulletList", json!({"type": "paragraph"})),
        ] {
            let body = body(kind, kept);
            assert_eq!(repair_title_block(body.clone()), body);
        }
    }

    #[test]
    fn replacements_that_add_formatting_still_go_through_markdown() {
        let body = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Budget is 10k"}]}]}"#;
        let edit = |new: &str| {
            edit_in_place(
                body,
                "Budget is 10k\n",
                &format!("Budget is {new}\n"),
                "10k",
                new,
            )
        };
        assert!(edit("12k").is_some());
        assert!(edit("**12k**").is_none());
    }

    #[tokio::test]
    async fn completed_formatting_is_applied_only_when_nothing_else_is_lost() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("formatting.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(&runtime, "INSERT INTO sessions (id) VALUES ('open')").await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body) VALUES ('summary', 'open', 'summary', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"*10k"}]}]}')"#).await;
        assert_eq!(correct(&runtime, "*10k", "*12k*").await, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&summary(&runtime).await.1).unwrap(),
            json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "12k", "marks": [{"type": "italic"}]}]}]})
        );
        sql(&runtime, r#"UPDATE session_documents SET body = '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"*10k"}]},{"type":"fileAttachment","attrs":{"name":"agenda.pdf","attachmentId":"file"}}]}' WHERE id = 'summary'"#).await;
        assert_eq!(correct(&runtime, "*10k", "*12k*").await, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&summary(&runtime).await.1).unwrap(),
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "*12k*"}]},
                {"type": "fileAttachment", "attrs": {"name": "agenda.pdf", "attachmentId": "file"}},
            ]})
        );
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn a_repeated_word_is_never_edited_somewhere_else() {
        let hidden = r#"{"type":"unknown","content":[{"type":"text","text":"ha"}]},"#;
        let edit = |hidden: &str| {
            let body = format!(
                r#"{{"type":"doc","content":[{hidden}{{"type":"paragraph","content":[{{"type":"text","text":"ha "}},{{"type":"text","text":"ha","marks":[{{"type":"highlight"}}]}},{{"type":"text","text":"."}}]}}]}}"#
            );
            edit_in_place(&body, "ha ha.\n", "ha ha ha.\n", "ha.", "ha ha.")
        };
        let next: Value = serde_json::from_str(&edit("").unwrap()).unwrap();
        assert_eq!(next["content"][0]["content"][0]["text"], "ha ");
        assert_eq!(next["content"][0]["content"][1]["text"], "ha ha");
        assert!(edit(hidden).is_none());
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

    #[tokio::test]
    async fn a_move_refuses_notes_whose_stored_content_changed_during_review() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("move.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('from', 'From'), ('to', 'To')",
        )
        .await;
        sql(&runtime, r#"INSERT INTO session_documents (id, session_id, kind, body)
            SELECT value, value, 'note', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Agenda"}]}]}'
            FROM json_each('["from","to"]')"#).await;
        sql(&runtime, "INSERT INTO session_documents (id, session_id, kind) VALUES ('summary', 'from', 'summary')").await;
        sql(
            &runtime,
            "INSERT INTO transcripts (id, session_id) VALUES ('transcript', 'from')",
        )
        .await;
        sql(
            &runtime,
            "INSERT INTO action_items (id, session_id) VALUES ('task', 'from')",
        )
        .await;
        let approvals = Approvals::default();
        let execute = crate::meeting::tools::executor(runtime.clone(), approvals.clone(), None);
        let stored = async || {
            let mut stored = Vec::new();
            for table in [
                "SELECT * FROM session_documents ORDER BY id",
                "SELECT * FROM session_document_versions ORDER BY id",
                "SELECT * FROM transcripts",
                "SELECT * FROM action_items",
            ] {
                stored.push(rows(&runtime, table, vec![]).await.unwrap());
            }
            stored
        };
        for (case, change) in [
            (
                "source edited during review",
                r#"UPDATE session_documents SET body = json_insert(body, '$.content[#]', json('{"type":"table"}')) WHERE id = 'from'"#,
            ),
            (
                "target edited during review",
                r#"UPDATE session_documents SET body = json_insert(body, '$.content[#]', json('{"type":"table"}')) WHERE id = 'to'"#,
            ),
            (
                "source edited as the move commits",
                r#"CREATE TRIGGER edited AFTER UPDATE ON transcripts BEGIN UPDATE session_documents SET body = json_insert(body, '$.content[#]', json('{"type":"table"}')) WHERE id = 'from'; END"#,
            ),
            (
                "target edited as the move commits",
                r#"CREATE TRIGGER edited AFTER UPDATE ON transcripts BEGIN UPDATE session_documents SET body = json_insert(body, '$.content[#]', json('{"type":"table"}')) WHERE id = 'to'; END"#,
            ),
        ] {
            let moved = tokio::spawn(execute(
                MeetingTool::MoveMeetingContents {
                    source_meeting_id: Some("from".into()),
                    target_meeting_id: "to".into(),
                },
                ToolContext {
                    call_id: "move".into(),
                    review: Some(std::sync::Arc::new(|_| true)),
                    ..Default::default()
                },
                CancellationToken::new(),
            ));
            pending(&approvals, "move").await;
            sql(&runtime, change).await;
            let before = stored().await;
            approvals.resolve("move", true);
            let moved = moved.await.unwrap().unwrap();
            assert_eq!(moved["status"], "error", "{case}: {moved}");
            assert_eq!(stored().await, before, "{case}");
            sql(&runtime, "DROP TRIGGER IF EXISTS edited").await;
        }
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn corrections_keep_the_surviving_speakers_word_and_split_legacy_words() {
        let words = [
            json!({"id":"a", "text":"um", "channel":0}),
            json!({"id":"b", "text":"yes", "channel":1}),
        ];
        let mut hints =
            json!([{"type":"provider_speaker_index","word_id":"a","value":{"speaker_index":2}}])
                .to_string();
        let (next, _) = replace_words(&words, &mut hints, "um yes", "yes").unwrap();
        assert_eq!(next, [words[1].clone()]);
        assert_eq!(hints, "[]");
        let legacy = [json!({"text":"OpenAI","speaker_index":1})];
        let (split, _) = replace_words(&legacy, &mut hints, "OpenAI", "Open AI").unwrap();
        assert_ne!(split[0]["id"], split[1]["id"]);
        assert!(
            split
                .iter()
                .all(|word| word["id"].is_string() && word["speaker_index"] == 1)
        );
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
        let (next, count) = replace_words(&words, &mut "[]".into(), "open ai", "OpenAI").unwrap();
        assert_eq!(count, 1);
        assert_eq!(next[0]["text"], "OpenAI");
        assert_eq!(next[0]["end_ms"], 200);
        assert_eq!(next[1]["text"], "rocks");
        assert_eq!(replace_loose("Jon-Snow", "jon snow", "x").1, 0);
        assert_eq!(
            keywords(["  Anarlog ".into(), "anarlog".into(), "x".into()]),
            vec!["Anarlog".to_owned()]
        );
    }
}
