use std::ops::Range;

use serde_json::{Value, json};

use super::{
    document::{Document, EditResult, NodeRef, inline_text, split_inline},
    model::Selection,
    sequence::Measured,
};

pub struct CopyPayload {
    pub text: String,
    pub metadata: String,
}

pub fn copy(document: &Document, selection: Selection, source: &str) -> EditResult<CopyPayload> {
    let mut range = selection.range();
    if range.start == 0 && range.end == document.units() {
        let mut blocks = Vec::new();
        document
            .root
            .children
            .visit(&mut |node| blocks.push(node.clone()));
        return payload(blocks, 0, source);
    }
    if !range.is_empty() && (range.start == 0 || range.end == document.units()) {
        let mut blocks = Vec::new();
        super::transform::copy_range(document, range)?.visit(&mut |node| blocks.push(node.clone()));
        return payload(blocks, 1, source);
    }
    if range.start == 0 {
        range.start = document.normalize_caret(range.start, false);
    }
    if range.end == document.units() {
        range.end = document.normalize_caret(range.end, true);
    }
    if range.start > range.end {
        range.end = range.start;
    }
    let from = document.resolve(range.start)?;
    let to = document.resolve(range.end)?;
    let mut blocks = Vec::new();
    if from.path == to.path {
        let (through, _) = split_inline(&from.node.children, to.offset)?;
        let (_, selected) = split_inline(&through, from.offset)?;
        blocks.push(from.node.with_children(selected));
    } else {
        super::transform::copy_range(document, range)?.visit(&mut |node| blocks.push(node.clone()));
    }
    payload(blocks, 1, source)
}

fn payload(blocks: Vec<NodeRef>, open: u8, source: &str) -> EditResult<CopyPayload> {
    let text = blocks
        .iter()
        .map(plain_block)
        .collect::<Vec<_>>()
        .join("\n\n");
    let metadata = json!({
        "anarlog-native-slice": 1,
        "openStart": open, "openEnd": open, "source": source,
        "content": blocks.iter().map(|block| block.value()).collect::<Vec<_>>(),
    })
    .to_string();
    Ok(CopyPayload { text, metadata })
}

pub fn parse_slice(metadata: &str, destination: &str) -> EditResult<(Document, bool)> {
    if metadata.trim_start().starts_with('<') {
        return super::html::parse(metadata);
    }
    if metadata.len() > super::document::MAX_BYTES {
        return Err("Clipboard slice exceeds 16 MiB".into());
    }
    let mut value: Value = serde_json::from_str(metadata).map_err(|error| error.to_string())?;
    if value["anarlog-native-slice"] != 1 {
        return Err("Unsupported rich clipboard format. Use explicit plain-text paste.".into());
    }
    let open = value["openStart"] == 1 && value["openEnd"] == 1;
    let mut content = value["content"].take();
    if value["source"] != destination {
        fresh_task_ids(&mut content);
    }
    let document = Document::parse(json!({"type":"doc", "content": content}).to_string().into())?;
    Ok((document, open))
}

fn fresh_task_ids(value: &mut Value) {
    match value {
        Value::Array(nodes) => nodes.iter_mut().for_each(fresh_task_ids),
        Value::Object(node) => {
            if node.get("type").and_then(Value::as_str) == Some("taskItem")
                && let Some(attrs) = node.get_mut("attrs").and_then(Value::as_object_mut)
            {
                attrs.insert("taskId".into(), json!(uuid::Uuid::new_v4().to_string()));
                attrs.insert("taskItemId".into(), json!(uuid::Uuid::new_v4().to_string()));
            }
            if let Some(content) = node.get_mut("content") {
                fresh_task_ids(content);
            }
        }
        _ => {}
    }
}

fn escape_image(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

fn plain_block(node: &NodeRef) -> String {
    if node.kind() == "image" {
        let alt = node.attr("alt").and_then(Value::as_str).unwrap_or("");
        let src = node.attr("src").and_then(Value::as_str).unwrap_or("");
        return format!("![{}]({})", escape_image(alt), escape_image(src));
    }
    if node.is_textblock() {
        let mut result = String::new();
        node.children.visit(&mut |child| {
            if child.text.is_some() || child.kind() == "hardBreak" {
                result.push_str(&inline_text(&super::sequence::Sequence::one(child.clone())));
            } else {
                result.push_str(
                    child
                        .attr("label")
                        .or_else(|| child.attr("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("\u{fffc}"),
                );
            }
        });
        return result;
    }
    let mut children = Vec::new();
    node.children
        .visit(&mut |child| children.push(plain_block(child)));
    children.join("\n\n")
}

pub fn text_for_range(document: &Document, range: std::ops::Range<usize>) -> EditResult<String> {
    if range.len() > 65_536 {
        return Err("Native text request exceeds the 64K window".into());
    }
    fn append(
        node: &NodeRef,
        start: usize,
        range: &std::ops::Range<usize>,
        output: &mut String,
    ) -> EditResult<()> {
        if range.start >= start + node.units() || range.end <= start {
            return Ok(());
        }
        if let Some(text) = &node.text {
            output.push_str(
                &text
                    .slice(
                        range.start.saturating_sub(start)..(range.end - start).min(text.units()),
                    )?
                    .as_string(),
            );
        } else if node.is_atom() {
            output.push(if node.kind() == "hardBreak" {
                '\n'
            } else {
                '\u{fffc}'
            });
        } else {
            let pad = usize::from(node.kind() != "doc");
            if pad == 1 && range.contains(&start) {
                output.push('\n');
            }
            let content_start = start + pad;
            if let Some((mut index, _, _)) = node
                .children
                .locate(range.start.saturating_sub(content_start))
            {
                while let Some(child) = node.children.get(index) {
                    let child_start = content_start + node.children.prefix(index);
                    if child_start >= range.end {
                        break;
                    }
                    append(child, child_start, range, output)?;
                    index += 1;
                }
            }
            if pad == 1 && range.contains(&(start + node.units() - 1)) {
                output.push('\n');
            }
        }
        Ok(())
    }
    if range.start > range.end || range.end > document.units() {
        return Err("Native range is outside document".into());
    }
    let mut output = String::new();
    append(&document.root, 0, &range, &mut output)?;
    Ok(output)
}

pub fn web_address(text: &str) -> Option<String> {
    let address = text.trim();
    if address.contains(char::is_whitespace) || !openable_link(address) {
        return None;
    }
    let url = url::Url::parse(address).ok()?;
    let real_host = url.domain().is_none_or(|domain| {
        domain.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
    });
    (real_host && url.username().is_empty() && url.password().is_none()).then(|| address.to_owned())
}

pub fn address_run(text: &str) -> Option<Range<usize>> {
    let lower = text.to_ascii_lowercase();
    let start = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min()?;
    let len = text[start..]
        .find(|c: char| !c.is_ascii_alphanumeric() && !"-._~:/?#[]@!$&'()*+,;=%".contains(c))
        .unwrap_or(text.len() - start);
    Some(start..start + len)
}

pub fn is_address(text: &str) -> bool {
    const FILE_TYPES: [&str; 15] = [
        "css", "csv", "doc", "docx", "html", "jpg", "js", "json", "pdf", "png", "ppt", "pptx",
        "txt", "xls", "xlsx",
    ];
    let text = text.trim_matches(|c: char| !c.is_alphanumeric());
    if text.contains(char::is_whitespace) {
        return false;
    }
    if text.contains("://") {
        return true;
    }
    let host = text.split(['/', ':', '?', '#']).next().unwrap_or_default();
    let ending = host.rsplit_once('.').map_or("", |(_, ending)| ending);
    ending.len() >= 2
        && (ending.bytes().all(|b| b.is_ascii_lowercase())
            || ending.bytes().all(|b| b.is_ascii_uppercase()))
        && !FILE_TYPES.contains(&ending.to_ascii_lowercase().as_str())
        && web_address(&format!("https://{text}")).is_some()
}

pub fn label_selected(document: &Document, range: std::ops::Range<usize>) -> bool {
    if range.is_empty() {
        return false;
    }
    let Ok(mut selected) = super::transform::copy_range(document, range) else {
        return false;
    };
    let label = loop {
        let Some(node) = selected.get(0).filter(|_| selected.len() == 1) else {
            return false;
        };
        if node.is_textblock() {
            break node.clone();
        }
        selected = node.children.clone();
    };
    let mut plain = label.kind() != "codeBlock";
    label.children.visit(&mut |node| {
        plain &= (node.text.is_some() || node.kind() == "hardBreak")
            && node.marks().iter().all(|mark| mark["type"] != "code");
    });
    let text = inline_text(&label.children);
    plain && !text.trim().is_empty() && !is_address(&text)
}

pub fn shows_only_address(fragment: &Document, address: &str) -> bool {
    fn collect(node: &NodeRef, url: &url::Url, shown: &mut String) -> bool {
        if let Some(text) = &node.text {
            shown.push_str(&text.as_string());
        }
        let mut same = (!node.is_atom() || node.kind() == "hardBreak")
            && node.marks().iter().all(|mark| {
                mark["type"] != "link"
                    || mark["attrs"]["href"]
                        .as_str()
                        .is_some_and(|href| url::Url::parse(href).as_ref() == Ok(url))
            });
        node.children
            .visit(&mut |child| same &= collect(child, url, shown));
        same
    }
    let mut shown = String::new();
    url::Url::parse(address).is_ok_and(|url| collect(&fragment.root, &url, &mut shown))
        && shown.trim() == address
}

pub fn system_address(href: &str) -> Option<String> {
    if href.starts_with("mailto:") {
        return Some(href.to_owned());
    }
    let (scheme, rest) = href.split_once(':')?;
    openable_link(href).then(|| format!("{}:{rest}", scheme.to_ascii_lowercase()))
}

pub fn openable_link(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && !href.chars().any(char::is_control)
        && href
            .split_once("://")
            .is_some_and(|(_, tail)| !tail.is_empty())
}
