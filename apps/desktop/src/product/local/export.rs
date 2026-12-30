use std::{
    collections::HashMap,
    io::Write,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::LazyLock,
};

use desktop_runtime::{Result, ServiceError};
use serde_json::{Value, json};

use super::{data::CanonicalMeeting, failure};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Pdf,
    Markdown,
    Text,
    Org,
    Canonical,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Markdown => "md",
            Self::Text => "txt",
            Self::Org => "org",
            Self::Canonical => "json",
        }
    }
}

pub fn sanitize_file_name(name: &str, fallback: &str) -> String {
    let safe = name
        .chars()
        .map(|ch| {
            if ch.is_control() || "<>:\"/\\|?*[]#^".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    let safe = safe.trim_end_matches([' ', '.']);
    if safe.is_empty() {
        fallback.to_owned()
    } else {
        safe.to_owned()
    }
}

#[derive(Clone, Debug)]
pub struct ExportOptions {
    pub format: Format,
    pub memo: bool,
    pub summary: bool,
    pub transcript: bool,
    pub summary_id: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: Format::Pdf,
            memo: false,
            summary: true,
            transcript: false,
            summary_id: None,
        }
    }
}

#[derive(Debug)]
pub enum ExportError {
    PdfRendering,
    Other(ServiceError),
}

impl From<ServiceError> for ExportError {
    fn from(error: ServiceError) -> Self {
        Self::Other(error)
    }
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PdfRendering => formatter.write_str("PDF rendering failed"),
            Self::Other(error) => error.fmt(formatter),
        }
    }
}

pub fn export(
    meeting: &CanonicalMeeting,
    options: &ExportOptions,
    path: &Path,
) -> std::result::Result<(), ExportError> {
    export_with(meeting, options, path, |path, input| {
        anlg_export_core::export_pdf(path, input)
    })
}

pub(super) fn export_with(
    meeting: &CanonicalMeeting,
    options: &ExportOptions,
    path: &Path,
    render_pdf: impl FnOnce(
        &Path,
        anlg_export_core::ExportInput,
    ) -> std::result::Result<(), anlg_export_core::Error>,
) -> std::result::Result<(), ExportError> {
    let parent = path
        .parent()
        .ok_or_else(|| failure("Export path has no parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(failure)?;
    if options.format == Format::Canonical {
        serde_json::to_writer_pretty(&mut temporary, meeting).map_err(failure)?;
    } else {
        let mut names = Vec::new();
        let input = content(meeting, options, &mut names)?;
        match options.format {
            Format::Pdf => {
                match catch_unwind(AssertUnwindSafe(|| render_pdf(temporary.path(), input))) {
                    Ok(Ok(())) => {}
                    Ok(Err(anlg_export_core::Error::Io(error))) => {
                        return Err(failure(error).into());
                    }
                    Ok(Err(_)) | Err(_) => return Err(ExportError::PdfRendering),
                }
            }
            format => {
                let text = insert_names(render_text(&input, format), &names);
                temporary.write_all(text.as_bytes()).map_err(failure)?;
            }
        }
    }
    temporary.as_file().sync_all().map_err(failure)?;
    temporary.persist(path).map_err(failure)?;
    Ok(())
}

pub fn content(
    meeting: &CanonicalMeeting,
    options: &ExportOptions,
    names: &mut Vec<(String, String)>,
) -> Result<anlg_export_core::ExportInput> {
    let mut memo = String::new();
    let mut summary = String::new();
    for document in &meeting.documents {
        let is_note = document["kind"].as_str().unwrap_or("note") == "note";
        if (is_note && !options.memo) || (!is_note && !options.summary) {
            continue;
        }
        if !is_note
            && options
                .summary_id
                .as_ref()
                .is_some_and(|id| document["id"].as_str() != Some(id))
        {
            continue;
        }
        let body = document["body"]
            .as_str()
            .ok_or_else(|| failure("Document lacks body"))?;
        let markdown = match document["body_format"].as_str() {
            Some("markdown") => body.trim().to_owned(),
            Some("prosemirror_json") => {
                let mut value: Value = serde_json::from_str(body).map_err(failure)?;
                replace_embeds_with_names(&mut value, options.format, names);
                ensure_renderable(&value)?;
                let markdown = anlg_tiptap::tiptap_json_to_md(&value).map_err(failure)?;
                if matches!(options.format, Format::Text | Format::Org) {
                    markdown
                } else {
                    insert_names(markdown, &std::mem::take(names))
                }
            }
            _ => {
                return Err(failure(
                    "Document format cannot be rendered. Use canonical JSON to preserve it.",
                ));
            }
        };
        let output = if is_note { &mut memo } else { &mut summary };
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&markdown);
    }
    let items = if options.transcript {
        super::transcript::render(meeting)?
    } else {
        Vec::new()
    };
    let mut first = None;
    let mut last = None;
    for transcript in &meeting.transcripts {
        if let Some(start) = transcript["started_at_ms"].as_i64() {
            first = Some(first.map_or(start, |value: i64| value.min(start)));
        }
        if let Some(end) = transcript["ended_at_ms"].as_i64() {
            last = Some(last.map_or(end, |value: i64| value.max(end)));
        }
    }
    Ok(anlg_export_core::ExportInput {
        enhanced_md: summary,
        memo_md: options.memo.then_some(memo),
        transcript: options
            .transcript
            .then_some(anlg_export_core::Transcript { items }),
        metadata: Some(anlg_export_core::ExportMetadata {
            title: meeting.title().into(),
            created_at: formatted_date(meeting.session["created_at"].as_str().unwrap_or("")),
            participants: meeting
                .participants
                .iter()
                .filter_map(|participant| {
                    let human = participant["human_id"].as_str().and_then(|id| {
                        meeting
                            .humans
                            .iter()
                            .find(|human| human["id"].as_str() == Some(id))
                    });
                    human
                        .and_then(|human| human["name"].as_str())
                        .filter(|name| !name.is_empty())
                        .or_else(|| participant["display_name"].as_str())
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .collect(),
            event_title: meeting.session["event_json"]
                .as_str()
                .and_then(|event| serde_json::from_str::<Value>(event).ok())
                .and_then(|event| event["title"].as_str().map(str::to_owned)),
            duration: first.zip(last).map(|(start, end)| {
                let minutes = (end - start).max(0) / 60_000;
                if minutes >= 60 {
                    format!("{}h {}m", minutes / 60, minutes % 60)
                } else {
                    format!("{minutes}m")
                }
            }),
        }),
    })
}

fn insert_names(text: String, names: &[(String, String)]) -> String {
    let Some((first, _)) = names.first() else {
        return text;
    };
    let texts: HashMap<_, _> = names
        .iter()
        .map(|(marker, text)| (marker.as_str(), text.as_str()))
        .collect();
    regex::Regex::new(&format!("{}[0-9a-f]{{8}}", &first[..24]))
        .expect("constant expression")
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            let marker = &captures[0];
            texts.get(marker).copied().unwrap_or(marker).to_owned()
        })
        .into_owned()
}

fn placeholder(names: &mut Vec<(String, String)>, text: String) -> String {
    let prefix = names.first().map_or_else(
        || uuid::Uuid::new_v4().simple().to_string()[..24].to_owned(),
        |(first, _)| first[..24].to_owned(),
    );
    let marker = format!("{prefix}{:08x}", names.len());
    names.push((marker.clone(), text));
    marker
}

fn plain_text(node: &Value) -> Option<String> {
    if node["type"] == "hardBreak" {
        return Some("\n".into());
    }
    let marks = node["marks"].as_array().map_or(&[][..], Vec::as_slice);
    if marks.iter().any(|mark| {
        !matches!(
            mark["type"].as_str(),
            Some("bold" | "italic" | "code" | "link")
        )
    }) {
        return None;
    }
    let text = match node["type"].as_str()? {
        "text" => node["text"].as_str()?.to_owned(),
        "mention-@" if node["content"].as_array().is_none_or(Vec::is_empty) => {
            node["attrs"]["label"]
                .as_str()?
                .replace(char::is_control, " ")
        }
        _ => return None,
    };
    let link = marks.iter().find(|mark| mark["type"] == "link");
    let attribute = |name: &str| link.and_then(|link| link["attrs"][name].as_str());
    let href = attribute("href").unwrap_or_default();
    Some(match attribute("title") {
        _ if href.is_empty() => text,
        Some(title) => format!("{text} ({href} \"{title}\")"),
        None if [href, href.trim_start_matches("mailto:")].contains(&text.as_str()) => text,
        None => format!("{text} ({href})"),
    })
}

fn replace_embeds_with_names(node: &mut Value, format: Format, names: &mut Vec<(String, String)>) {
    if node["type"] == "fileAttachment" {
        let name = node["attrs"]["name"]
            .as_str()
            .and_then(|name| name.rsplit(['/', '\\']).next())
            .unwrap_or_default()
            .replace(char::is_control, " ");
        let name = name.trim();
        let text = if name.is_empty() {
            json!({"type": "text", "text": "Attachment"})
        } else if matches!(format, Format::Text | Format::Org) {
            let prefix = if format == Format::Org { ": " } else { "" };
            json!({"type": "text", "text": placeholder(names, format!("{prefix}{name}"))})
        } else {
            json!({"type": "text", "text": name, "marks": [{"type": "code"}]})
        };
        *node = json!({"type": "paragraph", "content": [text]});
    } else if format == Format::Text && node["type"] == "image" {
        for name in ["alt", "src", "title"] {
            if let Some(text) = node["attrs"][name].as_str().filter(|text| !text.is_empty()) {
                let lines: Vec<_> = text
                    .split('\n')
                    .map(|line| placeholder(names, line.to_owned()))
                    .collect();
                node["attrs"][name] = json!(lines.join("\n"));
            }
        }
    } else {
        if format == Format::Text
            && node["type"] == "heading"
            && node["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .filter_map(plain_text)
                    .any(|text| text.contains('\n'))
            })
        {
            node["type"] = json!("paragraph");
        }
        let Some(children) = node.get_mut("content").and_then(Value::as_array_mut) else {
            return;
        };
        if let [.., mention, space] = children.as_slice()
            && mention["type"] == "mention-@"
            && space["text"]
                .as_str()
                .is_some_and(|text| text.trim().is_empty())
        {
            children.pop();
        }
        let mut nodes = std::mem::take(children).into_iter().peekable();
        while let Some(mut child) = nodes.next() {
            if format == Format::Org {
                keep_addresses(&mut child, names);
            }
            if format == Format::Text
                && let Some(mut text) = plain_text(&child)
            {
                while let Some(next) = nodes.peek().and_then(plain_text) {
                    text.push_str(&next);
                    nodes.next();
                }
                let text = text
                    .split('\n')
                    .map(|line| placeholder(names, line.to_owned()))
                    .collect::<Vec<_>>()
                    .join("\n");
                children.push(json!({"type": "text", "text": text}));
            } else if let Some(text) = mention_text(&child, format, names) {
                children.extend(text);
            } else {
                replace_embeds_with_names(&mut child, format, names);
                children.push(child);
            }
        }
    }
}

static ADDRESS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\w+://[^\s<>]*").expect("constant expression"));

fn keep_addresses(node: &mut Value, names: &mut Vec<(String, String)>) {
    let marks = node["marks"].as_array().map_or(&[][..], Vec::as_slice);
    let is_code = marks.iter().any(|mark| mark["type"] == "code");
    let link = marks.iter().position(|mark| mark["type"] == "link");
    let is_innermost = link.is_some_and(|link| link + 1 == marks.len());
    let (label, target) = if node["type"] == "image" {
        (&node["attrs"]["alt"], "/attrs/src".to_owned())
    } else {
        let link = link.unwrap_or_default();
        (&node["text"], format!("/marks/{link}/attrs/href"))
    };
    let label = label.as_str().unwrap_or_default().to_owned();
    let address = node.pointer(&target).and_then(Value::as_str);
    let address = address.unwrap_or_default().to_owned();
    if !label.contains('&') && !address.contains('&') {
        return;
    }
    let ampersand = placeholder(names, "&".into());
    let is_bare =
        is_innermost && [&*address, address.trim_start_matches("mailto:")].contains(&&*label);
    if is_bare {
        node["text"] = json!(label.replace('&', &ampersand));
    } else if node["type"] == "text" && !is_code {
        let text = ADDRESS.replace_all(&label, |captures: &regex::Captures<'_>| {
            captures[0].replace('&', &ampersand)
        });
        node["text"] = json!(text);
    }
    if address.contains('&')
        && let Some(target) = node.pointer_mut(&target)
    {
        let becomes_link = !is_bare
            && !label.is_empty()
            && !label.contains(']')
            && !address.contains(|ch: char| ch == '\\' || ch.is_control())
            && address.split_once(':').is_some_and(|(scheme, _)| {
                ["https", "http", "mailto"]
                    .iter()
                    .any(|kind| scheme.eq_ignore_ascii_case(kind))
            });
        *target = json!(if becomes_link {
            placeholder(names, address.replace('[', r"\[").replace(']', r"\]"))
        } else {
            address.replace('&', &ampersand)
        });
    }
}

fn mention_text(
    node: &Value,
    format: Format,
    names: &mut Vec<(String, String)>,
) -> Option<Vec<Value>> {
    if node["type"] != "mention-@"
        || node["content"]
            .as_array()
            .is_some_and(|content| !content.is_empty())
    {
        return None;
    }
    let label = node["attrs"]["label"]
        .as_str()?
        .replace(char::is_control, " ");
    let start = label.trim_start_matches(' ');
    let name = start.trim_end_matches(' ');
    let leading = label.len() - start.len();
    let trailing = start.len() - name.len();
    let plain = matches!(format, Format::Text | Format::Org);
    let space = if format == Format::Pdf { "\u{a0}" } else { " " };
    let before = if format == Format::Markdown && leading > 0 {
        format!("&#x20;{}", space.repeat(leading - 1))
    } else {
        space.repeat(leading)
    };
    let marks = node["marks"]
        .as_array()
        .filter(|_| !name.is_empty())
        .cloned()
        .unwrap_or_default();

    let mut literal = |text: String, marks: Vec<Value>| {
        let marker = placeholder(names, text);
        json!({"type": "text", "text": marker, "marks": marks})
    };
    let mut nodes = Vec::new();
    if leading > 0 {
        nodes.push(literal(before, Vec::new()));
    }
    nodes.push(if plain {
        literal(name.to_owned(), marks)
    } else if marks.iter().any(|mark| mark["type"] == "code") {
        json!({"type": "text", "text": name, "marks": marks})
    } else {
        literal(escape_markdown(name), marks)
    });
    if trailing > 0 {
        nodes.push(literal(space.repeat(trailing), Vec::new()));
    }
    Some(nodes)
}

fn escape_markdown(text: &str) -> String {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let mut escaped = String::with_capacity(text.len());
    for (index, ch) in text.char_indices() {
        let starts_block = (index == 0 && "#+-=>(".contains(ch))
            || (index > 0
                && index == digits
                && ".)".contains(ch)
                && text[index + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace));
        let starts_image = ch == '!' && index + 1 == text.len();
        if starts_block || starts_image || "\\`*_[]<&~".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn ensure_renderable(value: &Value) -> Result<()> {
    if let Some(kind) = value["type"].as_str()
        && ![
            "doc",
            "paragraph",
            "text",
            "heading",
            "bulletList",
            "orderedList",
            "listItem",
            "blockquote",
            "codeBlock",
            "hardBreak",
            "horizontalRule",
            "taskList",
            "taskItem",
            "image",
        ]
        .contains(&kind)
    {
        return Err(failure(format!(
            "Cannot render document node {kind}; export canonical JSON to preserve it"
        )));
    }
    if let Some(marks) = value["marks"].as_array() {
        for mark in marks {
            if !["bold", "italic", "strike", "code", "link"]
                .contains(&mark["type"].as_str().unwrap_or(""))
            {
                return Err(failure(
                    "Cannot render this document mark; export canonical JSON to preserve it",
                ));
            }
        }
    }
    if let Some(children) = value["content"].as_array() {
        for child in children {
            ensure_renderable(child)?;
        }
    }
    Ok(())
}

fn formatted_date(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%A, %B %-d, %Y at %-I:%M %p")
                .to_string()
        })
        .unwrap_or_else(|_| value.to_string())
}

fn render_text(input: &anlg_export_core::ExportInput, format: Format) -> String {
    let Some(metadata) = &input.metadata else {
        return String::new();
    };
    let mut lines = match format {
        Format::Text => vec![
            metadata.title.clone(),
            "=".repeat(metadata.title.encode_utf16().count()),
        ],
        Format::Org => vec![format!("#+TITLE: {}", metadata.title)],
        _ => vec![format!("# {}", metadata.title)],
    };
    if format == Format::Org {
        if !metadata.created_at.is_empty() {
            lines.push(format!("#+DATE: {}", metadata.created_at));
        }
        lines.extend([String::new(), "* Metadata".into()]);
    }
    for (key, value) in [
        ("Created", metadata.created_at.clone()),
        ("Participants", metadata.participants.join(", ")),
        ("Duration", metadata.duration.clone().unwrap_or_default()),
    ] {
        if value.is_empty() {
            continue;
        }
        lines.push(match format {
            Format::Text if key == "Created" => value,
            Format::Text => format!("{key}: {value}"),
            Format::Org => format!("- {key} :: {value}"),
            _ => format!("- {key}: {value}"),
        });
    }
    let transcript = input
        .transcript
        .as_ref()
        .map(|transcript| {
            transcript
                .items
                .iter()
                .map(|item| match &item.speaker {
                    Some(speaker) => format!("{speaker}: {}", item.text),
                    None => item.text.clone(),
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default();
    for (title, body) in [
        ("Memo", input.memo_md.as_deref().unwrap_or("")),
        ("Summary", input.enhanced_md.as_str()),
        ("Transcript", transcript.as_str()),
    ] {
        if body.is_empty() {
            continue;
        }
        lines.push(String::new());
        match format {
            Format::Text => {
                lines.push(title.into());
                lines.push("-".repeat(title.len()));
            }
            Format::Org => lines.push(format!("* {title}")),
            _ => lines.push(format!("## {title}")),
        }
        lines.push(if title == "Transcript" {
            body.into()
        } else {
            match format {
                Format::Text => markdown_to_text(body),
                Format::Org => markdown_to_org(body),
                _ => body.into(),
            }
        });
    }
    lines.join("\n")
}

fn markdown_to_text(markdown: &str) -> String {
    let mut output = markdown.to_owned();
    for (pattern, replacement) in [
        (r"(?m)^#{1,6}\s+", ""),
        (r"\[([^\]]+)\]\(([^)]+)\)", "$1 ($2)"),
        (r"(?m)^\s*[-*+]\s+", "• "),
        (r"(?m)^\s*\d+\.\s+", ""),
        (r"\*\*(.*?)\*\*", "$1"),
        (r"\*(.*?)\*", "$1"),
        (r"__(.*?)__", "$1"),
        (r"_(.*?)_", "$1"),
        (r"`([^`]+)`", "$1"),
        (r"\n{3,}", "\n\n"),
    ] {
        output = regex::Regex::new(pattern)
            .expect("constant expression")
            .replace_all(&output, replacement)
            .into_owned();
    }
    output.trim().into()
}

fn markdown_to_org(markdown: &str) -> String {
    let mut output = regex::Regex::new(r"(?m)^(#{1,6})\s+")
        .expect("constant expression")
        .replace_all(markdown, |captures: &regex::Captures<'_>| {
            format!("{} ", "*".repeat(captures[1].len()))
        })
        .into_owned();
    for (pattern, replacement) in [
        (r"\[([^\]]+)\]\(([^)]+)\)", "[[$2][$1]]"),
        (r"\*\*(.*?)\*\*", "*$1*"),
        (r"__(.*?)__", "*$1*"),
        (r"`([^`]+)`", "~$1~"),
    ] {
        output = regex::Regex::new(pattern)
            .expect("constant expression")
            .replace_all(&output, replacement)
            .into_owned();
    }
    output.trim().into()
}
