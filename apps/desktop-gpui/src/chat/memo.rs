//! Chat's "Add to Memos": appends a reply (or the text selected in it) to the attached note's
//! memo.

use desktop_runtime::{
    CancellationToken, DocumentSnapshot, Result, RuntimeHandle, SaveDocument, ServiceError,
    SessionId,
};
use serde_json::{Value, json};

use crate::meeting::model::failure;

/// The TipTap document to add: a whole reply keeps its Markdown (headings, lists, emphasis);
/// a selection is plain text, one paragraph per line.
pub fn fragment(text: &str, markdown: bool) -> Result<Value> {
    let document = if markdown {
        anlg_tiptap::md_to_tiptap_json(text).map_err(failure)?
    } else {
        let content: Vec<Value> = text
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .map(|line| json!({"type": "paragraph", "content": [{"type": "text", "text": line}]}))
            .collect();
        json!({"type": "doc", "content": content})
    };
    if blocks(&document).is_empty() {
        return Err(failure("Nothing to add"));
    }
    Ok(document)
}

fn blocks(document: &Value) -> &[Value] {
    document["content"].as_array().map_or(&[], Vec::as_slice)
}

fn blank(node: &Value) -> bool {
    node["type"] == "paragraph" && node["content"].as_array().is_none_or(Vec::is_empty)
}

/// `memo` with `fragment`'s blocks after its last one, one blank paragraph apart, the same
/// rule the open editor follows (`EditorModel::append_blocks`).
pub fn append(memo: &Value, fragment: &Value) -> Value {
    let existing = blocks(memo);
    let added = blocks(fragment);
    let ends_blank = existing.last().is_some_and(blank);
    let mut content: Vec<Value> = if existing.is_empty() || (existing.len() == 1 && ends_blank) {
        Vec::new()
    } else {
        existing.to_vec()
    };
    if !content.is_empty() && !ends_blank {
        content.push(json!({"type": "paragraph"}));
    }
    content.extend(added.iter().cloned());
    let mut memo = if memo.is_object() {
        memo.clone()
    } else {
        json!({"type": "doc"})
    };
    memo["content"] = Value::Array(content);
    memo
}

/// Appends to the stored memo when no editor has it open: read, append, then save against the
/// revision read, so a concurrent edit fails instead of being overwritten.
pub async fn append_stored(
    runtime: RuntimeHandle,
    session: SessionId,
    fragment: Value,
) -> Result<()> {
    let base = runtime
        .open_session(session.clone(), CancellationToken::new())?
        .receive()
        .await?
        .note
        .unwrap_or_else(|| DocumentSnapshot::unsaved_note(session));
    let memo: Value = if base.body.trim().is_empty() {
        json!({"type": "doc", "content": []})
    } else if base.body_format.as_ref() == "markdown" {
        anlg_tiptap::md_to_tiptap_json(&base.body).map_err(failure)?
    } else {
        serde_json::from_str(&base.body).map_err(failure)?
    };
    let body = append(&memo, &fragment).to_string().into();
    runtime
        .save_document(SaveDocument { base, body })?
        .receive()
        .await
        .map_err(|error| match error {
            ServiceError::Conflict => failure("The memo changed while adding. Try again."),
            error => error,
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(content: Value) -> Value {
        json!({"type": "doc", "content": content})
    }

    #[test]
    fn adding_to_a_memo_keeps_its_content_and_replaces_an_empty_one() {
        let added = fragment("## Next steps\n\n- **Ship** it", true).unwrap();
        let first = blocks(&added)[0].clone();
        assert_eq!(first["type"], "heading");

        let empty = append(&doc(json!([{"type": "paragraph"}])), &added);
        assert_eq!(blocks(&empty), blocks(&added));

        let text = json!({"type": "paragraph", "content": [{"type": "text", "text": "Mine"}]});
        let filled = append(&doc(json!([text.clone()])), &added);
        assert_eq!(blocks(&filled)[0], text);
        assert!(blank(&blocks(&filled)[1]));
        assert_eq!(blocks(&filled)[2], first);

        let trailing = append(&doc(json!([text.clone(), {"type": "paragraph"}])), &added);
        assert_eq!(blocks(&trailing).len(), blocks(&filled).len());

        // A selection is added as typed, not as Markdown.
        let selected = fragment("# not a heading\n\nsecond", false).unwrap();
        assert_eq!(blocks(&selected).len(), 2);
        assert_eq!(
            blocks(&selected)[0]["content"][0]["text"],
            "# not a heading"
        );
        assert!(fragment("  \n", false).is_err());
    }
}
