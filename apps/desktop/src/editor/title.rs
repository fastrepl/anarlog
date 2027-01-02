use serde_json::{Value, json};

use super::{document::NodeRef, sequence::Sequence};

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
        return Some(document.to_string());
    }
    let heading = json!({
        "type": "heading",
        "attrs": {"level": 1},
        "content": [{"type": "text", "text": title}],
    });
    match blocks.first() {
        Some(first) if is_title_heading(first) && text(first).trim() == title => return None,
        Some(first)
            if (first["type"] == "paragraph" && text(first).trim() == title)
                || (is_title_heading(first) && text(first).trim().is_empty()) =>
        {
            blocks[0] = heading
        }
        _ => blocks.insert(0, heading),
    }
    Some(document.to_string())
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

pub(crate) fn without_title_line(body: &str, title: &str) -> Option<String> {
    let title = title.trim();
    let Ok(mut document) = serde_json::from_str::<Value>(body) else {
        let body = body.trim();
        let (heading, rest) = body.split_once('\n').unwrap_or((body, ""));
        return (heading.strip_prefix("# ")?.trim() == title).then(|| rest.to_owned());
    };
    let blocks = document.get_mut("content")?.as_array_mut()?;
    let first = blocks.first()?;
    if !is_title_heading(first) || text(first).trim() != title {
        return None;
    }
    blocks.remove(0);
    Some(document.to_string())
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
    fn only_the_title_heading_is_left_out() {
        let title = "분기 계획 회의 🗓️ ".repeat(30);
        let body = |level: u8, heading: &str| {
            json!({"type": "doc", "content": [
                {"type": "heading", "attrs": {"level": level}, "content": [{"type": "text", "text": heading}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Budget"}]}
            ]})
            .to_string()
        };
        let rest = without_title_line(&body(1, &title), &title).unwrap();
        assert_eq!(first_line_title(&rest).as_deref(), Some("Budget"));
        assert_eq!(without_title_line(&body(2, &title), &title), None);
        assert_eq!(without_title_line(&body(1, "Sync notes"), "Sync"), None);
        assert_eq!(
            without_title_line("# Sync\nBudget", "Sync").as_deref(),
            Some("Budget")
        );
        assert_eq!(without_title_line("# Sync notes\nBudget", "Sync"), None);
    }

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
