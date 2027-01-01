use serde_json::{Value, json};

use crate::editor::document::Document;

pub fn document(source: &str) -> Option<Document> {
    let lines = source.split('\n').collect::<Vec<_>>();
    let parse = |content: Vec<Value>| {
        let document = json!({"type": "doc", "content": content});
        (text(&document) == source)
            .then(|| Document::parse(document.to_string().into()).ok())
            .flatten()
    };
    parse(blocks(&lines))
        .or_else(|| parse(lines.iter().map(|line| paragraph(literal(line))).collect()))
}

pub fn text(document: &Value) -> String {
    let mut lines = Vec::new();
    for block in content(document) {
        block_lines(block, &mut lines);
    }
    lines.join("\n")
}

fn content(node: &Value) -> &[Value] {
    node["content"].as_array().map_or(&[], Vec::as_slice)
}

fn blocks(lines: &[&str]) -> Vec<Value> {
    let mut blocks = Vec::new();
    let mut rest = lines;
    while let Some(line) = rest.first() {
        let (block, used) = structured(rest)
            .filter(|(block, used)| {
                let mut written = Vec::new();
                block_lines(block, &mut written);
                written == rest[..*used]
            })
            .unwrap_or_else(|| (paragraph(inline(line)), 1));
        blocks.push(block);
        rest = &rest[used..];
    }
    blocks
}

fn structured(lines: &[&str]) -> Option<(Value, usize)> {
    let line = lines[0];
    if line == "---" {
        return Some((json!({"type": "horizontalRule"}), 1));
    }
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(title) = line[hashes..].strip_prefix(' ')
    {
        let mut heading = json!({"type": "heading", "attrs": {"level": hashes}});
        with_content(&mut heading, inline(title));
        return Some((heading, 1));
    }
    if let Some(language) = line.strip_prefix("```") {
        let end = lines.iter().skip(1).position(|line| *line == "```")? + 1;
        let code = lines[1..end].join("\n");
        let mut block = json!({"type": "codeBlock", "attrs": {"language": (!language.is_empty()).then_some(language)}});
        with_content(&mut block, literal(&code));
        return Some((block, end + 1));
    }
    let quoted = lines
        .iter()
        .map_while(|line| {
            (*line == ">")
                .then_some("")
                .or_else(|| line.strip_prefix("> ").filter(|text| !text.is_empty()))
        })
        .collect::<Vec<_>>();
    if !quoted.is_empty() {
        return Some((
            json!({"type": "blockquote", "content": blocks(&quoted)}),
            quoted.len(),
        ));
    }
    list(lines, 0)
}

#[derive(Clone, Copy, PartialEq)]
enum Marker {
    Bullet,
    Task(bool),
    Ordered(u64),
}

fn marker(line: &str, indent: usize) -> Option<(Marker, &str)> {
    let line = line.strip_prefix(&" ".repeat(indent))?;
    if let Some(item) = line.strip_prefix("- ") {
        return Some(match item.strip_prefix("[ ] ") {
            Some(task) => (Marker::Task(false), task),
            None => match item.strip_prefix("[x] ") {
                Some(task) => (Marker::Task(true), task),
                None => (Marker::Bullet, item),
            },
        });
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let item = line[digits..].strip_prefix(". ")?;
    let number = line[..digits].parse::<u64>().ok()?;
    (digits <= 9 && number.to_string() == line[..digits]).then_some((Marker::Ordered(number), item))
}

fn pad(marker: &str) -> usize {
    if marker.starts_with('-') {
        2
    } else {
        marker.len()
    }
}

fn is_list(node: &Value) -> bool {
    matches!(
        node["type"].as_str(),
        Some("bulletList" | "orderedList" | "taskList")
    )
}

fn list(lines: &[&str], indent: usize) -> Option<(Value, usize)> {
    let (first, _) = marker(lines[0], indent)?;
    let kind = |marker: Marker| match marker {
        Marker::Bullet => "bulletList",
        Marker::Task(_) => "taskList",
        Marker::Ordered(_) => "orderedList",
    };
    let mut items: Vec<Value> = Vec::new();
    let mut item_pad = 0;
    let mut used = 0;
    while let Some(line) = lines.get(used) {
        let next = marker(line, indent).filter(|(marker, _)| match (first, *marker) {
            (Marker::Ordered(start), Marker::Ordered(number)) => {
                number == start + items.len() as u64
            }
            (first, marker) => kind(first) == kind(marker),
        });
        if let Some((marker, text)) = next {
            let mut item = match marker {
                Marker::Task(done) => json!({"type": "taskItem", "attrs": {
                    "checked": done,
                    "status": if done { "done" } else { "todo" },
                }}),
                _ => json!({"type": "listItem"}),
            };
            item["content"] = json!([paragraph(inline(text))]);
            item_pad = match marker {
                Marker::Ordered(number) => number.to_string().len() + 2,
                _ => 2,
            };
            items.push(item);
            used += 1;
            continue;
        }
        let column = line.len() - line.trim_start_matches(' ').len();
        let Some(item) = items.last_mut() else { break };
        if column < indent + 2 {
            break;
        }
        let Some((mut nested, count)) = list(&lines[used..], column) else {
            break;
        };
        if column - indent != item_pad {
            nested["attrs"]["indent"] = json!(column - indent);
        }
        item["content"].as_array_mut()?.push(nested);
        used += count;
    }
    let mut node = json!({"type": kind(first), "content": items});
    if let Marker::Ordered(start) = first {
        node["attrs"] = json!({"start": start});
    }
    Some((node, used))
}

fn item_marker(list: &Value, item: &Value, index: usize) -> String {
    match list["type"].as_str() {
        Some("orderedList") => format!(
            "{}. ",
            list["attrs"]["start"].as_u64().unwrap_or(1) + index as u64
        ),
        Some("taskList") if task_done(item) => "- [x] ".into(),
        Some("taskList") => "- [ ] ".into(),
        _ => "- ".into(),
    }
}

fn task_done(item: &Value) -> bool {
    match &item["attrs"]["status"] {
        Value::Null => false,
        Value::Bool(done) => *done,
        Value::String(status) if status == "done" => true,
        Value::String(status) if status == "todo" || status == "in_progress" => false,
        _ => item["attrs"]["checked"] == true,
    }
}

fn block_lines(block: &Value, lines: &mut Vec<String>) {
    match block["type"].as_str().unwrap_or_default() {
        "paragraph" => lines.extend(inline_lines(content(block))),
        "heading" => {
            let mut written = inline_lines(content(block)).into_iter();
            let hashes =
                "#".repeat(block["attrs"]["level"].as_u64().unwrap_or(1).clamp(1, 6) as usize);
            lines.push(format!("{hashes} {}", written.next().unwrap_or_default()));
            lines.extend(written);
        }
        "horizontalRule" => lines.push("---".into()),
        "codeBlock" => {
            lines.push(format!(
                "```{}",
                block["attrs"]["language"].as_str().unwrap_or_default()
            ));
            let code = content(block)
                .iter()
                .filter_map(|text| text["text"].as_str())
                .collect::<String>();
            lines.extend(code.split('\n').map(str::to_owned));
            lines.push("```".into());
        }
        "blockquote" => {
            let mut quoted = Vec::new();
            for child in content(block) {
                block_lines(child, &mut quoted);
            }
            lines.extend(quoted.into_iter().map(|line| {
                if line.is_empty() {
                    ">".into()
                } else {
                    format!("> {line}")
                }
            }));
        }
        "bulletList" | "orderedList" | "taskList" => {
            for (index, item) in content(block).iter().enumerate() {
                let marker = item_marker(block, item, index);
                let mut first = Some(marker.clone());
                let mut list_above = None;
                let mut next_number = None;
                for child in content(item) {
                    let mut written = Vec::new();
                    block_lines(child, &mut written);
                    let indent = match child["attrs"]["indent"].as_u64() {
                        Some(indent) if is_list(child) => indent as usize,
                        _ => pad(&marker),
                    };
                    let indent = list_above.map_or(indent, |above: usize| indent.min(above + 1));
                    let start = (child["type"] == "orderedList")
                        .then(|| child["attrs"]["start"].as_u64().unwrap_or(1));
                    let continues =
                        start.is_some() && start == next_number && list_above == Some(indent);
                    let indent = indent + usize::from(continues);
                    next_number = start.map(|start| start + content(child).len() as u64);
                    list_above = is_list(child).then_some(indent);
                    let indent = " ".repeat(indent);
                    let mut written = written.into_iter();
                    if let Some(marker) = first.take() {
                        if child["type"] == "paragraph" {
                            lines.push(format!("{marker}{}", written.next().unwrap_or_default()));
                        } else {
                            lines.push(marker);
                        }
                    }
                    lines.extend(written.map(|line| {
                        if line.is_empty() {
                            line
                        } else {
                            format!("{indent}{line}")
                        }
                    }));
                }
                lines.extend(first);
            }
        }
        _ => {
            let markdown =
                anlg_tiptap::tiptap_json_to_md(&json!({"type": "doc", "content": [block]}))
                    .unwrap_or_default();
            lines.extend(
                markdown
                    .trim_end_matches('\n')
                    .split('\n')
                    .map(str::to_owned),
            );
        }
    }
}

fn paragraph(inline: Vec<Value>) -> Value {
    let mut paragraph = json!({"type": "paragraph"});
    with_content(&mut paragraph, inline);
    paragraph
}

fn with_content(node: &mut Value, inline: Vec<Value>) {
    if !inline.is_empty() {
        node["content"] = inline.into();
    }
}

fn literal(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({"type": "text", "text": text})]
    }
}

fn inline(line: &str) -> Vec<Value> {
    let marked = anlg_tiptap::md_to_tiptap_json(line)
        .ok()
        .and_then(|document| match content(&document) {
            [paragraph] if paragraph["type"] == "paragraph" => Some(content(paragraph).to_vec()),
            _ => None,
        });
    match marked {
        Some(marked) if marked.iter().all(|node| node["type"] == "text") => {
            [highlighted(&marked), marked]
                .into_iter()
                .find(|inline| inline_lines(inline).join("\n") == line)
                .unwrap_or_else(|| literal(line))
        }
        _ => literal(line),
    }
}

fn highlighted(inline: &[Value]) -> Vec<Value> {
    let mut nodes = Vec::new();
    for node in inline {
        let code = has_mark(node, "code");
        let piece = |text: &str, highlight: bool| {
            let mut piece = node.clone();
            piece["text"] = text.into();
            if highlight {
                let mut marks = piece["marks"].as_array().cloned().unwrap_or_default();
                marks.push(json!({"type": "highlight"}));
                piece["marks"] = marks.into();
            }
            piece
        };
        let mut rest = node["text"].as_str().unwrap_or_default();
        while !code && let Some(open) = rest.find("==") {
            let inner = &rest[open + 2..];
            let Some(close) = inner
                .find("==")
                .filter(|close| highlightable(&inner[..*close]))
            else {
                break;
            };
            if open > 0 {
                nodes.push(piece(&rest[..open], false));
            }
            nodes.push(piece(&inner[..close], true));
            rest = &inner[close + 2..];
        }
        if !rest.is_empty() {
            nodes.push(piece(rest, false));
        }
    }
    nodes
}

fn highlightable(text: &str) -> bool {
    !text.is_empty()
        && text.trim() == text
        && !text.starts_with('=')
        && !text.ends_with('=')
        && !text.contains("==")
}

fn has_mark(node: &Value, mark: &str) -> bool {
    node["marks"]
        .as_array()
        .is_some_and(|marks| marks.iter().any(|candidate| candidate["type"] == mark))
}

fn inline_lines(inline: &[Value]) -> Vec<String> {
    inline
        .split(|node| node["type"] == "hardBreak")
        .map(|segment| {
            let segment = segment.iter().map(highlight_as_text).collect::<Vec<_>>();
            if segment.iter().all(|node| {
                node["type"] == "text" && node["marks"].as_array().is_none_or(Vec::is_empty)
            }) {
                return segment
                    .iter()
                    .filter_map(|node| node["text"].as_str())
                    .collect();
            }
            let document =
                json!({"type": "doc", "content": [{"type": "paragraph", "content": segment}]});
            anlg_tiptap::tiptap_json_to_md(&document)
                .map(|markdown| markdown.trim_end_matches('\n').to_owned())
                .unwrap_or_else(|_| {
                    segment
                        .iter()
                        .filter_map(|node| node["text"].as_str())
                        .collect()
                })
        })
        .collect()
}

fn highlight_as_text(node: &Value) -> Value {
    let mut node = node.clone();
    if has_mark(&node, "highlight") {
        if let Some(marks) = node["marks"].as_array_mut() {
            marks.retain(|mark| mark["type"] != "highlight");
        }
        let text = node["text"].as_str().unwrap_or_default();
        let inner = text.trim();
        if highlightable(inner) {
            let start = text.len() - text.trim_start().len();
            let end = start + inner.len();
            node["text"] = format!("{}=={inner}=={}", &text[..start], &text[end..]).into();
        }
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(source: &str) -> Value {
        document(source).expect("the editor opens it").root.value()
    }

    #[test]
    fn prompts_write_back_unchanged_and_render_as_note_blocks() {
        let auto =
            anlg_template_app::template_source(anlg_template_app::EditableTemplate::EnhanceFormat);
        for source in [
            auto,
            "# Next Steps\n- Owner: deadline\n\n## Risks\n- Use # (h1) headings, not ## or ###",
            "- Top\n  - Nested\n    - Deeper\n- Next\n\n\n1. First\n2. Second\n   - Under\n1. Again",
            "- Four spaces\n    - child\n* star\n+ plus\n-tight\n  - orphan\n 9. odd\n010. zero",
            "- [ ] open\n- [x] done\n- [X] upper\n> quote\n>\n> > nested\n>tight\n> ",
            "```jinja\n{% if x %}\n\n{{ x }}\n{% endif %}\n```\n```\n```\n```\nunclosed",
            "**bold** *italic* `code` [link](https://example.com)\n__b__ _i_ \\*x\\* a * b ***",
            "Title\n=====\n| a | b |\n|---|---|\n<u>u</u> &amp; <https://example.com> ![i](x.png)",
            "trailing  \n\tTab\r\nCRLF\n    code\n#tag\n#\n####### seven\n#  two\n---\n***\n- ",
            "{% if a == 1 %}x{% elif a==2 %}y ==b== `==c==` **==d==** ==== ===e=== ==f",
            "",
            "\n",
            " ",
        ] {
            assert_eq!(text(&value(source)), source, "{source:?}");
        }

        let note = value("# Next Steps\n- Top\n  - Nested\n\n**Bold** keeps # (h1)");
        let blocks = note["content"].as_array().unwrap();
        let kinds = blocks
            .iter()
            .map(|block| &block["type"])
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["heading", "bulletList", "paragraph", "paragraph"]);
        assert_eq!(blocks[0]["content"][0]["text"], "Next Steps");
        assert_eq!(blocks[1]["content"][0]["content"][1]["type"], "bulletList");
        assert_eq!(blocks[3]["content"][0]["marks"][0]["type"], "bold");
        assert_eq!(blocks[3]["content"][1]["text"], " keeps # (h1)");
    }

    #[test]
    fn a_nested_row_made_a_task_keeps_its_indent_and_the_rows_below_it() {
        let mut editor = crate::editor::model::EditorModel::new(
            document("- Top\n    - First\n    - Second\n    - Third").unwrap(),
        );
        let row = (0..editor.document.units())
            .find(|&position| {
                editor.document.resolve(position).is_ok_and(|row| {
                    crate::editor::document::inline_text(&row.node.children) == "Second"
                })
            })
            .unwrap();
        editor.select(crate::editor::model::Selection::caret(row));
        editor.set_list("taskList").unwrap();
        assert_eq!(
            text(&editor.document.root.value()),
            "- Top\n    - First\n    - [ ] Second\n    - Third"
        );
    }

    #[test]
    fn typing_a_task_on_a_nested_row_keeps_its_indent_and_the_rows_below_it() {
        for (source, row, expected) in [
            (
                "- Top\n    - First\n    - Second\n    - Third",
                "Second",
                "- Top\n    - First\n    - [ ] Second\n    - Third",
            ),
            (
                "- Top\n    - [x] Done\n    - Next\n    1. After",
                "Next",
                "- Top\n    - [x] Done\n    - [ ] Next\n    1. After",
            ),
        ] {
            let mut editor = crate::editor::model::EditorModel::new(document(source).unwrap());
            let start = (0..editor.document.units())
                .filter_map(|position| editor.document.resolve(position).ok())
                .find(|found| crate::editor::document::inline_text(&found.node.children) == row)
                .unwrap()
                .start;
            editor.select(crate::editor::model::Selection::caret(start));
            for key in ["[", "]", " "] {
                let caret = editor.selection.head;
                editor.type_text(caret..caret, key).unwrap();
            }
            assert_eq!(text(&editor.document.root.value()), expected);
        }
    }

    #[test]
    fn converting_a_row_keeps_the_saved_indent_of_the_lists_beside_it() {
        use crate::editor::model::{EditorModel, Selection};

        for (kind, source, expected) in [
            (
                "taskList",
                "- Top\n  - Row\n   - [x] Done",
                "- Top\n  - [ ] Row\n   - [x] Done",
            ),
            (
                "taskList",
                "- Top\n    - Row\n   - [ ] Keep",
                "- Top\n    - [ ] Row\n   - [ ] Keep",
            ),
            (
                "bulletList",
                "- Top\n    - First\n   1. Row\n  - Third",
                "- Top\n    - First\n   - Row\n  - Third",
            ),
            (
                "orderedList",
                "- Top\n  1. First\n   - Row\n    3. Third",
                "- Top\n  1. First\n   2. Row\n    3. Third",
            ),
            (
                "orderedList",
                "- Top\n    1. First\n    - Row\n    3. Third",
                "- Top\n    1. First\n    2. Row\n    3. Third",
            ),
        ] {
            let mut editor = EditorModel::new(document(source).unwrap());
            let row = (0..editor.document.units())
                .filter_map(|position| editor.document.resolve(position).ok())
                .find(|row| crate::editor::document::inline_text(&row.node.children) == "Row")
                .unwrap();
            editor.select(Selection::caret(row.start));
            editor.set_list(kind).unwrap();
            let saved = text(&editor.document.root.value());
            assert_eq!(saved, expected);
            assert_eq!(text(&value(&saved)), expected);
        }
    }

    #[test]
    fn a_typed_highlight_saves_as_typed_and_reopens_highlighted() {
        let mut editor =
            crate::editor::model::EditorModel::new(document("Ask for ==note=").unwrap());
        editor.type_text(16..16, "=").unwrap();
        let typed = editor.document.root.value();
        assert_eq!(
            typed["content"][0]["content"][1]["marks"][0]["type"],
            "highlight"
        );

        let saved = text(&typed);
        assert_eq!(saved, "Ask for ==note==");
        assert_eq!(value(&saved), typed);

        let marked =
            |text: &str| json!({"type": "text", "text": text, "marks": [{"type": "highlight"}]});
        let selected = json!({"type": "doc", "content": [{"type": "paragraph", "content": [
            marked("a=b"), {"type": "text", "text": " and"}, marked(" spaced "), {"type": "text", "text": "end"},
        ]}]});
        let saved = text(&selected);
        assert_eq!(saved, "==a=b== and ==spaced== end");
        let reopened = value(&saved);
        let highlights = content(&reopened["content"][0])
            .iter()
            .filter(|node| has_mark(node, "highlight"))
            .map(|node| &node["text"])
            .collect::<Vec<_>>();
        assert_eq!(highlights, ["a=b", "spaced"]);
    }

    #[test]
    fn a_list_below_another_reopens_beside_it() {
        let staggered = "- Top\n  - First\n   1. Second\n    - Third\n        - Under";
        let mut note = value(staggered);
        assert_eq!(text(&note), staggered);

        let nested = &mut note["content"][0]["content"][0]["content"];
        nested.as_array_mut().unwrap().remove(2);
        let saved = text(&note);
        assert_eq!(saved, "- Top\n  - First\n   - Third\n       - Under");
        let reopened = value(&saved);
        let kinds = content(&reopened["content"][0]["content"][0])
            .iter()
            .map(|block| &block["type"])
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["paragraph", "bulletList", "bulletList"]);
    }

    #[test]
    fn a_numbered_list_below_another_keeps_its_number_after_reopening() {
        use crate::editor::model::{EditorModel, Selection};

        let open = |source: &str, row: &str| {
            let mut editor = EditorModel::new(document(source).unwrap());
            let end = (0..=editor.document.units())
                .find_map(|position| {
                    let block = editor.document.resolve(position).ok()?;
                    let children = &block.node.children;
                    (crate::editor::document::inline_text(children) == row)
                        .then(|| block.start + children.units())
                })
                .unwrap();
            editor.select(Selection::caret(end));
            editor
        };
        let mut editor = open(
            "- Parent\n  - A\n   9. Lift\n    1. First\n   2. Second",
            "Lift",
        );
        assert!(editor.move_list_item(true).unwrap());
        let saved = text(&editor.document.root.value());
        assert_eq!(saved, "- Lift\n- Parent\n  - A\n   1. First\n    2. Second");

        let mut editor = open(&saved, "First");
        editor.split_block().unwrap();
        let caret = editor.selection.head;
        editor.type_text(caret..caret, "New").unwrap();
        assert_eq!(
            text(&editor.document.root.value()),
            "- Lift\n- Parent\n  - A\n   1. First\n   2. New\n    2. Second"
        );
    }
}
