use serde_json::{Value, json};

use super::{
    document::{NodeRef, inline_text},
    sequence::Sequence,
};

fn text(node: &Value) -> String {
    node["text"].as_str().unwrap_or_default().to_owned()
        + &node["content"]
            .as_array()
            .map(|children| children.iter().map(text).collect::<String>())
            .unwrap_or_default()
}

fn is_title_heading(node: &Value) -> bool {
    node["type"] == "heading" && node["attrs"]["level"] == 1
}

pub fn ensure_first_line_title(body: &str, title: &str) -> Option<String> {
    with_first_line_title(body, title).map(|(body, _)| body)
}

pub(super) fn with_first_line_title(body: &str, title: &str) -> Option<(String, bool)> {
    let title = title.trim();
    let mut document: Value = if body.trim().is_empty() {
        json!({"type": "doc", "content": []})
    } else {
        serde_json::from_str(body).ok()?
    };
    let blocks = document["content"].as_array_mut()?;
    if title.is_empty() {
        if blocks.first().is_some_and(is_title_heading) {
            return None;
        }
        blocks.insert(0, json!({"type":"heading","attrs":{"level":1}}));
        return Some((document.to_string(), true));
    }
    let heading = json!({
        "type": "heading",
        "attrs": {"level": 1},
        "content": [{"type": "text", "text": title}],
    });
    let added = match blocks.first() {
        Some(first) if is_title_heading(first) && text(first).trim() == title => return None,
        Some(first)
            if (first["type"] == "paragraph" && text(first).trim() == title)
                || (is_title_heading(first) && text(first).trim().is_empty()) =>
        {
            blocks[0] = heading;
            false
        }
        _ => {
            blocks.insert(0, heading);
            true
        }
    };
    Some((document.to_string(), added))
}

pub fn first_line_title(body: &str) -> Option<String> {
    let document: Value = serde_json::from_str(body).ok()?;
    let title = document["content"]
        .get(0)
        .map(text)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !title.is_empty() {
        Some(title)
    } else if text(&document).trim().is_empty() {
        None
    } else {
        Some(String::new())
    }
}

pub(super) fn is_below_first_line(body: &str, title: &str) -> bool {
    let title = title.trim();
    let Ok(document) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let first = text(&document["content"][0]);
    let second = &document["content"][1];
    !first.trim().is_empty()
        && first.trim() != title
        && is_title_heading(second)
        && text(second).trim() == title
}

pub(super) fn line_text(block: &NodeRef) -> String {
    text(&block.value()).trim().to_owned()
}

pub(super) fn is_title(block: &NodeRef, title: &str) -> bool {
    block.kind() == "heading"
        && block.attr("level").and_then(Value::as_u64) == Some(1)
        && inline_text(&block.children).trim() == title
}

pub(super) fn is_pristine(blocks: &Sequence<NodeRef>) -> bool {
    match blocks.len() {
        0 => true,
        1 => blocks
            .get(0)
            .is_some_and(|block| block.kind() == "paragraph" && block.children.len() == 0),
        _ => false,
    }
}

pub fn template_body(sections: &[&str]) -> Option<Value> {
    let content: Vec<Value> = sections
        .iter()
        .map(|title| title.trim())
        .filter(|title| !title.is_empty())
        .flat_map(|title| {
            [
                json!({"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": title}]}),
                json!({"type": "paragraph"}),
            ]
        })
        .collect();
    (!content.is_empty()).then(|| json!({"type": "doc", "content": content}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_gain_the_title_line_only_when_missing() {
        let titled = r#"{"type":"doc","content":[{"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Sync"}]}]}"#;
        assert_eq!(ensure_first_line_title(titled, "Sync"), None);
        let body = r#"{"type":"doc","content":[{"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"Decisions"}]}]}"#;
        let ensured: Value =
            serde_json::from_str(&ensure_first_line_title(body, "Sync").unwrap()).unwrap();
        assert_eq!(text(&ensured["content"][0]), "Sync");
        assert_eq!(text(&ensured["content"][1]), "Decisions");
        let empty = ensure_first_line_title("", "Sync").unwrap();
        assert_eq!(first_line_title(&empty).as_deref(), Some("Sync"));
        assert_eq!(ensure_first_line_title(body, "  "), None);
        let paragraph = r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Summary body"}]}]}"#;
        let untitled: Value =
            serde_json::from_str(&ensure_first_line_title(paragraph, "").unwrap()).unwrap();
        assert!(is_title_heading(&untitled["content"][0]));
        assert_eq!(text(&untitled["content"][1]), "Summary body");
    }

    #[test]
    fn templates_fill_only_pristine_memos_with_their_sections() {
        let pristine = |body: Value| {
            let document =
                super::super::document::Document::parse(body.to_string().into()).unwrap();
            is_pristine(&document.root.children)
        };
        assert!(pristine(
            json!({"type": "doc", "content": [{"type": "paragraph"}]})
        ));
        assert!(!pristine(
            json!({"type": "doc", "content": [{"type": "paragraph"}, {"type": "paragraph"}]})
        ));
        assert!(!pristine(
            json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]})
        ));
        let body = template_body(&["Goals", " ", "Risks"]).unwrap();
        assert_eq!(body["content"].as_array().unwrap().len(), 4);
        assert_eq!(text(&body["content"][2]), "Risks");
        assert_eq!(template_body(&["", "  "]), None);
    }

    #[test]
    fn the_first_line_names_the_note() {
        let body = |first: &str| {
            format!(
                r#"{{"type":"doc","content":[{{"type":"heading","attrs":{{"level":1}},"content":[{first}]}},{{"type":"paragraph","content":[{{"type":"text","text":"Body"}}]}}]}}"#
            )
        };
        assert_eq!(
            first_line_title(&body(r#"{"type":"text","text":" Renamed "}"#)).as_deref(),
            Some("Renamed")
        );
        assert_eq!(first_line_title(&body("")).as_deref(), Some(""));
        assert_eq!(
            first_line_title(r#"{"type":"doc","content":[{"type":"paragraph"}]}"#),
            None
        );
    }
}
