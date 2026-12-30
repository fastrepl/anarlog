use html5ever::{parse_document, tendril::TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use serde_json::{Map, Value, json};

use super::document::{Document, EditResult};

pub fn parse(html: &str) -> EditResult<(Document, bool)> {
    parse_with_mail_links(html).map(|(document, _)| (document, true))
}

pub fn parse_with_mail_links(html: &str) -> EditResult<(Document, bool)> {
    if html.len() > 1024 * 1024 {
        return Err("HTML clipboard exceeds 1 MiB".into());
    }
    let dom = parse_document(RcDom::default(), Default::default()).one(html);
    let mut state = State {
        budget: 50_000,
        omitted: 0,
        mail_links: false,
        inherited: Inherited {
            weight: 400,
            keeps_lines: false,
        },
    };
    let content = blocks(convert(&dom.document, &[], 0, &mut state)?)?;
    if state.omitted > 0 && !has_content(&content) {
        return Err("HTML has no supported content; paste as plain text".into());
    }
    Document::parse(json!({"type":"doc","content":content}).to_string().into())
        .map(|document| (document, state.mail_links))
}

struct State {
    budget: usize,
    omitted: usize,
    mail_links: bool,
    inherited: Inherited,
}

#[derive(Clone, Copy)]
struct Inherited {
    weight: u16,
    keeps_lines: bool,
}

impl State {
    fn enter(&mut self, depth: usize) -> EditResult<()> {
        if depth > 64 || self.budget == 0 {
            return Err("HTML clipboard exceeds structural limits".into());
        }
        self.budget -= 1;
        Ok(())
    }
}

fn unsupported(tag: &str) -> String {
    format!("HTML contains {tag}; paste as plain text to omit it")
}

fn has_content(nodes: &[Value]) -> bool {
    nodes.iter().any(|node| match node["type"].as_str() {
        Some("text") => node["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty()),
        Some("image" | "fileAttachment" | "mention-@") => true,
        _ => node["content"]
            .as_array()
            .is_some_and(|content| has_content(content)),
    })
}

fn lone_drawing(nodes: &[Value]) -> bool {
    let (mut drawing, mut content) = (false, false);
    for node in nodes {
        let text = node["text"].as_str().filter(|_| node["lines"] == true);
        let (before, after) = match text.and_then(|text| text.split_once('\n')) {
            Some((before, rest)) => (before, rest.rsplit('\n').next().unwrap_or(rest)),
            None if node["type"] == "hardBreak" => ("", ""),
            None => {
                drawing |= node["type"] == "svg";
                content |= has_content(std::slice::from_ref(node));
                continue;
            }
        };
        if drawing && !content && before.trim().is_empty() {
            return true;
        }
        (drawing, content) = (false, !after.trim().is_empty());
    }
    drawing && !content
}

fn without_icons(nodes: Vec<Value>) -> EditResult<Vec<Value>> {
    if lone_drawing(&nodes) {
        return Err(unsupported("svg"));
    }
    let mut kept = Vec::with_capacity(nodes.len());
    for mut node in nodes {
        if node["type"] != "svg" {
            if let Some(node) = node.as_object_mut() {
                node.remove("lines");
            }
            append(&mut kept, node);
        }
    }
    Ok(kept)
}

fn plain_drawing(
    handle: &Handle,
    hidden: bool,
    depth: usize,
    state: &mut State,
) -> EditResult<bool> {
    state.enter(depth)?;
    match &handle.data {
        NodeData::Text { contents } => return Ok(contents.borrow().trim().is_empty()),
        NodeData::Element { name, attrs, .. } => {
            let plain = attrs.borrow().iter().all(|attr| {
                let outside = |value: &str| {
                    let target = value.trim_start().trim_start_matches(['"', '\'']);
                    !target.starts_with('#')
                };
                let value = attr.value.to_ascii_lowercase();
                !value.split("url(").skip(1).any(outside)
                    && match attr.name.local.as_ref() {
                        "href" => value.starts_with('#'),
                        "aria-label" | "aria-labelledby" => hidden,
                        "role" => hidden || value != "img",
                        name => !name.starts_with("on"),
                    }
            });
            if !plain {
                return Ok(false);
            }
            if matches!(name.local.as_ref(), "title" | "desc") {
                return Ok(handle.children.borrow().iter().all(|child| {
                    matches!(&child.data, NodeData::Text { contents }
                        if hidden || contents.borrow().trim().is_empty())
                }));
            }
            let shape = matches!(
                name.local.as_ref(),
                "svg"
                    | "g"
                    | "path"
                    | "circle"
                    | "ellipse"
                    | "line"
                    | "polyline"
                    | "polygon"
                    | "rect"
                    | "defs"
                    | "symbol"
                    | "use"
                    | "clipPath"
                    | "mask"
                    | "linearGradient"
                    | "radialGradient"
                    | "stop"
            );
            if !shape {
                return Ok(false);
            }
        }
        _ => {}
    }
    for child in handle.children.borrow().iter() {
        if !plain_drawing(child, hidden, depth + 1, state)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn mail_link(href: &str) -> bool {
    href.split_once(':').is_some_and(|(scheme, address)| {
        scheme.eq_ignore_ascii_case("mailto")
            && !address.trim().is_empty()
            && !address.chars().any(char::is_control)
    })
}

fn style_marks(tag: &str, style: &str, inherited: Inherited, marks: &mut Vec<Value>) -> Inherited {
    let mut keeps_lines = tag == "pre" || inherited.keeps_lines;
    let mut weight = matches!(tag, "b" | "strong").then_some(700);
    let mut italic = matches!(tag, "i" | "em").then_some(true);
    let mut decoration = "underline line-through";
    let style = style.to_ascii_lowercase();
    let mut declarations: Vec<_> = style
        .split(';')
        .filter_map(|entry| entry.split_once(':'))
        .map(
            |(name, value)| match value.trim().strip_suffix("!important") {
                Some(value) => (name.trim(), value.trim_end(), true),
                None => (name.trim(), value.trim(), false),
            },
        )
        .collect();
    declarations.sort_by_key(|&(_, _, important)| important);
    for (name, value, _) in declarations {
        match name {
            "font-weight" => match value {
                "bold" => weight = Some(700),
                "normal" | "initial" => weight = Some(400),
                "bolder" => {
                    weight = Some(match inherited.weight {
                        0..350 => 400,
                        350..550 => 700,
                        weight => weight.max(900),
                    });
                }
                "lighter" => {
                    weight = Some(match inherited.weight {
                        weight @ 0..550 => weight.min(100),
                        550..750 => 400,
                        _ => 700,
                    });
                }
                _ => weight = value.parse().ok().or(weight),
            },
            "font-style" => match value.split_ascii_whitespace().next() {
                Some("italic" | "oblique") => italic = Some(true),
                Some("normal" | "initial") => italic = Some(false),
                _ => {}
            },
            "white-space" | "white-space-collapse" => {
                let has = |words: &[&str]| {
                    value
                        .split_ascii_whitespace()
                        .any(|word| words.contains(&word))
                };
                if has(&[
                    "pre",
                    "pre-wrap",
                    "pre-line",
                    "break-spaces",
                    "preserve",
                    "preserve-breaks",
                ]) {
                    keeps_lines = true;
                } else if has(&["normal", "nowrap", "wrap", "collapse", "initial"]) {
                    keeps_lines = false;
                }
            }
            "text-decoration" | "text-decoration-line"
                if value
                    .split_ascii_whitespace()
                    .any(|word| matches!(word, "none" | "underline" | "line-through")) =>
            {
                decoration = value;
            }
            _ => {}
        }
    }
    let mut bold = weight.map(|weight| weight >= 600);
    let mut resolved = weight.unwrap_or(inherited.weight);
    if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "th") {
        bold = bold.filter(|bold| !bold);
        resolved = weight.unwrap_or(700).min(700);
    }
    let decorated = |line| decoration.split_ascii_whitespace().any(|word| word == line);
    let strike = matches!(tag, "s" | "del" | "strike") && decorated("line-through");
    let underline = tag == "u" && decorated("underline");
    for (mark, on) in [
        ("bold", bold),
        ("italic", italic),
        ("strike", strike.then_some(true)),
        ("underline", underline.then_some(true)),
        ("highlight", (tag == "mark").then_some(true)),
        ("code", (tag == "code").then_some(true)),
    ] {
        match on {
            Some(true) if marks.iter().all(|kept| kept["type"] != mark) => {
                marks.push(json!({"type":mark}));
            }
            Some(false) => marks.retain(|kept| kept["type"] != mark),
            _ => {}
        }
    }
    Inherited {
        weight: resolved,
        keeps_lines,
    }
}

fn append(nodes: &mut Vec<Value>, node: Value) {
    if let Some(last) = nodes.last_mut()
        && last["marks"] == node["marks"]
        && last["lines"] == node["lines"]
        && let Some(text) = node["text"].as_str()
        && let Some(Value::String(current)) = last.get_mut("text")
    {
        current.push_str(text);
        return;
    }
    nodes.push(node);
}

fn blocks(content: Vec<Value>) -> EditResult<Vec<Value>> {
    let mut result = Vec::new();
    let mut inline = Vec::new();
    for child in content {
        if matches!(
            child["type"].as_str(),
            Some("text" | "hardBreak" | "mention-@" | "appLink" | "svg")
        ) {
            inline.push(child);
        } else {
            if !inline.is_empty() {
                let inline = without_icons(std::mem::take(&mut inline))?;
                result.push(json!({"type":"paragraph","content":inline}));
            }
            result.push(child);
        }
    }
    if !inline.is_empty() || result.is_empty() {
        result.push(json!({"type":"paragraph","content":without_icons(inline)?}));
    }
    Ok(result)
}

fn convert(
    handle: &Handle,
    marks: &[Value],
    depth: usize,
    state: &mut State,
) -> EditResult<Vec<Value>> {
    state.enter(depth)?;
    if let NodeData::Text { contents } = &handle.data {
        let text = contents.borrow();
        let (before, rest) = text.split_at(text.len() - text.trim_start().len());
        let (words, after) = rest.split_at(rest.trim_end().len());
        let mut spacing = marks.to_vec();
        spacing.retain(|mark| mark["type"] != "bold" && mark["type"] != "italic");
        return Ok([
            (before, &spacing[..]),
            (words, marks),
            (after, &spacing[..]),
        ]
        .into_iter()
        .filter(|(text, _)| !text.is_empty())
        .map(|(text, marks)| {
            let lines = state.inherited.keeps_lines;
            json!({"type":"text","text":text,"marks":marks,"lines":lines})
        })
        .collect());
    }
    let (tag, attrs) = if let NodeData::Element { name, attrs, .. } = &handle.data {
        (
            name.local.as_ref(),
            attrs
                .borrow()
                .iter()
                .map(|attr| {
                    (
                        attr.name.local.to_string(),
                        Value::String(attr.value.to_string()),
                    )
                })
                .collect::<Map<_, _>>(),
        )
    } else {
        ("", Map::new())
    };
    let attr = |name: &str| attrs.get(name).and_then(Value::as_str);
    if matches!(
        tag,
        "script" | "style" | "meta" | "link" | "head" | "noscript"
    ) {
        return Ok(vec![]);
    }
    if tag == "svg" {
        let hidden = attr("aria-hidden") == Some("true")
            || matches!(attr("role"), Some("presentation" | "none"));
        if !plain_drawing(handle, hidden, depth, state)? {
            return Err(unsupported(tag));
        }
        state.omitted += 1;
        return Ok(if hidden {
            vec![]
        } else {
            vec![json!({"type":"svg"})]
        });
    }
    if matches!(tag, "iframe" | "object" | "embed" | "video" | "audio") {
        return Err(unsupported(tag));
    }
    let mut marks = marks.to_vec();
    let inherited = state.inherited;
    state.inherited = style_marks(
        tag,
        attr("style").unwrap_or_default(),
        inherited,
        &mut marks,
    );
    if tag == "a"
        && let Some(href) = attr("href")
    {
        if super::clipboard::openable_link(href) {
            marks.push(json!({"type":"link","attrs":{"href":href,"target":attr("target")}}));
        } else if mail_link(href) {
            state.omitted += 1;
            state.mail_links = true;
        } else {
            return Err("HTML link uses an unsupported scheme".into());
        }
    }
    let omitted = state.omitted;
    let mut children = Vec::new();
    for child in handle.children.borrow().iter() {
        for node in convert(child, &marks, depth + 1, state)? {
            append(&mut children, node);
        }
    }
    state.inherited = inherited;
    let kind = match tag {
        "p" => "paragraph",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        "blockquote" => "blockquote",
        "pre" => "codeBlock",
        "ul" if attr("data-type") == Some("taskList") => "taskList",
        "ul" => "bulletList",
        "ol" => "orderedList",
        "li" if attr("data-type") == Some("taskItem") => "taskItem",
        "li" => "listItem",
        "table" => "table",
        "tr" => "tableRow",
        "td" => "tableCell",
        "th" => "tableHeader",
        "br" => "hardBreak",
        "hr" => "horizontalRule",
        "img" => "image",
        "span" if attr("data-mention") == Some("true") => "mention-@",
        "div" if attr("data-type") == Some("file-attachment") => "fileAttachment",
        "div" | "section" | "article" => return blocks(children),
        _ => return Ok(children),
    };
    let mut node_attrs = Map::new();
    match kind {
        "heading" => {
            node_attrs.insert("level".into(), json!(tag[1..].parse::<u8>().unwrap_or(1)));
        }
        "orderedList" => {
            node_attrs.insert(
                "start".into(),
                json!(
                    attr("start")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(1)
                ),
            );
        }
        "tableCell" | "tableHeader" => {
            for key in ["colspan", "rowspan"] {
                node_attrs.insert(
                    key.into(),
                    json!(
                        attr(key)
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(1)
                            .clamp(1, 1000)
                    ),
                );
            }
            if let Some(widths) = attr("data-colwidth") {
                node_attrs.insert(
                    "colwidth".into(),
                    widths
                        .split(',')
                        .filter_map(|s| s.parse::<u64>().ok())
                        .collect::<Vec<_>>()
                        .into(),
                );
            }
        }
        "taskItem" => {
            let status = match attr("data-status") {
                Some(status @ ("todo" | "in_progress" | "done")) => status,
                _ if attr("data-checked") == Some("true") => "done",
                _ => "todo",
            };
            node_attrs = json!({
                "taskId": uuid::Uuid::new_v4().to_string(),
                "taskItemId": uuid::Uuid::new_v4().to_string(),
                "checked": status == "done", "status": status
            })
            .as_object()
            .expect("attrs")
            .clone();
        }
        "image" => {
            for (html, name) in [
                ("data-attachment-id", "attachmentId"),
                ("data-shared-attachment-id", "sharedAttachmentId"),
            ] {
                if let Some(id) = attr(html) {
                    node_attrs.insert(name.into(), json!(id));
                }
            }
            let raw_title = attr("title").filter(|title| !title.is_empty());
            let (title_width, _) = super::document::parse_image_title_metadata(raw_title);
            let explicit_width = attr("data-editor-width")
                .and_then(|width| width.parse::<f64>().ok())
                .filter(|width| width.is_finite())
                .map(|width| {
                    width.round().clamp(
                        super::document::MIN_IMAGE_WIDTH,
                        super::document::MAX_IMAGE_WIDTH,
                    )
                });
            if let Some(width) = explicit_width.or(title_width) {
                node_attrs.insert("editorWidth".into(), json!(width as u64));
            }
            for dim in ["width", "height"] {
                if let Some(value) = attr(dim)
                    .and_then(|raw| raw.trim().parse::<u32>().ok())
                    .filter(|&value| value > 0)
                {
                    node_attrs.insert(dim.into(), json!(value));
                }
            }
            if let Some(title) = raw_title {
                node_attrs.insert("title".into(), json!(title));
            }
            for key in ["src", "alt"] {
                if let Some(value) = attr(key) {
                    if key == "src"
                        && (node_attrs.contains_key("attachmentId")
                            || node_attrs.contains_key("sharedAttachmentId"))
                    {
                        continue;
                    }
                    if key == "src" && !super::clipboard::openable_link(value) {
                        return Err(
                            "HTML image requires an HTTP(S) source or attachment import".into()
                        );
                    }
                    node_attrs.insert(key.into(), json!(value));
                }
            }
        }
        "fileAttachment" => {
            for (html, name) in [
                ("data-attachment-id", "attachmentId"),
                ("data-shared-attachment-id", "sharedAttachmentId"),
                ("data-name", "name"),
                ("data-mime-type", "mimeType"),
                ("data-src", "src"),
            ] {
                if let Some(value) = attr(html) {
                    node_attrs.insert(name.into(), json!(value));
                }
            }
            if let Some(size) = attr("data-size").and_then(|s| s.parse::<u64>().ok()) {
                node_attrs.insert("size".into(), json!(size));
            }
        }
        "mention-@" => {
            for key in ["id", "label", "type"] {
                if let Some(value) = attr(&format!("data-{key}")) {
                    node_attrs.insert(key.into(), json!(value));
                }
            }
        }
        _ => {}
    }
    if matches!(
        kind,
        "tableCell" | "tableHeader" | "listItem" | "taskItem" | "blockquote"
    ) {
        children = blocks(children)?;
    }
    if matches!(kind, "tableCell" | "tableHeader")
        && state.omitted > omitted
        && !has_content(&children)
    {
        return Err("HTML has a table cell with no supported content; paste as plain text".into());
    }
    children = without_icons(children)?;
    if matches!(
        kind,
        "table" | "tableRow" | "bulletList" | "orderedList" | "taskList"
    ) {
        children.retain(|child| {
            !(child["type"] == "text"
                && child["text"]
                    .as_str()
                    .is_some_and(|text| text.trim().is_empty()))
        });
    }
    if kind == "codeBlock" {
        for child in &mut children {
            if let Some(object) = child.as_object_mut() {
                object.remove("marks");
            }
        }
    }
    if matches!(
        kind,
        "hardBreak" | "horizontalRule" | "image" | "fileAttachment" | "mention-@"
    ) {
        return Ok(vec![json!({"type":kind,"attrs":node_attrs})]);
    }
    Ok(vec![
        json!({"type":kind,"attrs":node_attrs,"content":children}),
    ])
}
