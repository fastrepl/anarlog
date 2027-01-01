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
    let mut spare = MAX_REPEATED_FORMAT_BYTES;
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
                replace_embeds_with_names(&mut value, options.format, names, &mut spare);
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

static LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\S(?:[^\r\n]*\S)?").expect("constant expression"));
static WEB_ADDRESS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)https?://|www\.").expect("constant expression"));
static PUNCTUATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[\p{P}\p{Cf}～--\x{200D}\x{E0020}-\x{E007F}]").expect("constant expression")
});
static TARGET: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\\()<>[:cntrl:]]|&#?\w+;").expect("constant expression"));

const MAX_REPEATED_FORMAT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum FormatEdge {
    None,
    Word,
    Symbol,
    Punctuation,
}

impl FormatEdge {
    fn of(node: &Value, at_end: bool, format: Format) -> Self {
        let text = node["text"].as_str().unwrap_or_default();
        let has = |kinds: [&str; 2]| {
            node["marks"].as_array().is_some_and(|marks| {
                marks
                    .iter()
                    .any(|mark| kinds.iter().any(|kind| mark["type"] == *kind))
            })
        };
        let edge = |text: &str| {
            let mut chars = text.chars();
            if at_end {
                chars.next_back()
            } else {
                chars.next()
            }
        };
        let is_address = || {
            let mut words = text.split_whitespace();
            let word = if at_end {
                words.next_back()
            } else {
                words.next()
            };
            format == Format::Markdown
                && word
                    .is_some_and(|word| edge(&escape_around_addresses(word, false)) != edge(word))
        };
        match edge(text) {
            Some(ch) if has(["bold", "italic"]) && !ch.is_whitespace() => {
                if ch.is_ascii_punctuation() || has(["link", "code"]) || is_address() {
                    Self::Punctuation
                } else if ch.is_alphanumeric() {
                    Self::Word
                } else {
                    Self::Symbol
                }
            }
            _ => Self::None,
        }
    }

    fn is_unclear_beside(self, other: Self) -> bool {
        matches!(other, Self::Punctuation | Self::Symbol)
            || (self == Self::Symbol && other != Self::None)
    }
}

fn typed_text(
    mut node: Value,
    before: FormatEdge,
    next: Option<&Value>,
    format: Format,
    names: &mut Vec<(String, String)>,
    spare: &mut usize,
) -> Vec<Value> {
    let plain = node["marks"].as_array().is_none_or(Vec::is_empty);
    let after = next.map_or(FormatEdge::None, |next| FormatEdge::of(next, false, format));
    let encodes_first = FormatEdge::of(&node, false, format).is_unclear_beside(before);
    let encodes_last = FormatEdge::of(&node, true, format).is_unclear_beside(after);
    let text = node["text"].as_str().unwrap_or_default().to_owned();
    let first_name = names.len();
    let mut links = Vec::new();
    if let Some(marks) = node["marks"].as_array_mut() {
        marks.sort_by_key(|mark| mark["type"] == "code");
        let code = marks.last().is_some_and(|mark| mark["type"] == "code");
        let own_address = !code
            && WEB_ADDRESS
                .find(&text)
                .is_some_and(|scheme| scheme.start() == 0 && scheme.end() < text.len())
            && !text
                .contains(|ch: char| ch.is_whitespace() || ch.is_control() || "<>".contains(ch));
        let mut literal = None;
        marks.retain_mut(|mark| {
            if mark["type"] != "link" {
                return true;
            }
            if own_address && mark["attrs"]["href"] == *text && mark["attrs"]["title"].is_null() {
                literal = Some(literal_address(&text, &text));
                return false;
            }
            escape_attributes(mark, names);
            links.push(mark.clone());
            true
        });
        if let Some(literal) = literal {
            node["text"] = json!(placeholder(names, literal));
            return vec![node];
        }
        if code {
            return vec![node];
        }
    }
    let marks = node["marks"].as_array().cloned().unwrap_or_default();
    let edge = |space: &str| {
        if space.contains(['\r', '\n']) {
            &[][..]
        } else {
            &links[..]
        }
    };
    let is_blank_line = |space: &str| space.replace("\r\n", "\n").matches(['\r', '\n']).count() > 1;
    let list_indent = format!("&#x20;{:64}", "");
    let list_indent_size = list_indent.len();
    let indent = if format == Format::Pdf && !marks.is_empty() && text.contains(['\r', '\n']) {
        placeholder(names, list_indent)
    } else {
        String::new()
    };
    let has_empty_line = |space: &str| {
        let space = space.replace("\r\n", "\n").replace('\r', "\n");
        space.contains("\n\n")
    };
    let indented = |space: &str| {
        if space.contains(['\r', '\n']) && !has_empty_line(space) {
            format!("{space}{indent}")
        } else {
            space.to_owned()
        }
    };
    let mut parts: Vec<(&[Value], String)> = Vec::new();
    let mut push = |marks, text: &str| match parts.last_mut() {
        _ if text.is_empty() => {}
        Some((last, joined)) if *last == marks => joined.push_str(text),
        _ => parts.push((marks, text.to_owned())),
    };
    let mut reopening = None;
    let mut end = 0;
    for line in LINE.find_iter(&text) {
        let space = &text[end..line.start()];
        if end == 0 && format == Format::Pdf && !links.is_empty() && !has_empty_line(space) {
            push(&links, space);
        } else if end == 0 {
            push(edge(space), &indented(space));
        } else if is_blank_line(space) && !marks.is_empty() {
            let is_first = reopening.is_none();
            let (close, open, size) =
                reopening.get_or_insert_with(|| reopen_format(&marks, first_name, names));
            let gap = indented(space);
            let size = *size + if gap == space { 0 } else { list_indent_size };
            if is_first || size <= *spare {
                *spare = spare.saturating_sub(size);
                push(&marks, &format!("{close}{gap}{open}"));
            } else {
                push(
                    &marks,
                    &(placeholder(names, "  ".into())
                        + "\n"
                        + &placeholder(names, "&#x20;".into())),
                );
            }
        } else {
            push(&marks, space);
        }
        let mut literal = if !links.is_empty() {
            escape_label(line.as_str())
        } else if format == Format::Pdf {
            escape_markdown(line.as_str())
        } else {
            escape_around_addresses(line.as_str(), plain && next.is_none() && !encodes_first)
        };
        if links.is_empty() && encodes_first && line.start() == 0 {
            encode_first(&mut literal);
        }
        if next.is_none() && line.end() == text.len() && literal.ends_with(r"\!") {
            literal.replace_range(literal.len() - 2.., "!");
        }
        if links.is_empty() && encodes_last && line.end() == text.len() {
            encode_last(&mut literal);
        }
        push(&marks, &placeholder(names, literal));
        end = line.end();
    }
    let space = &text[end..];
    if end == 0 && !links.is_empty() && !is_blank_line(space) {
        push(&links, space);
    } else {
        if end == 0 && !links.is_empty() {
            push(&links, &placeholder(names, "&nbsp;".into()));
        }
        let continues = next.is_some_and(|next| {
            let text = next["text"].as_str().unwrap_or_default();
            let mut marks = next["marks"].as_array().into_iter().flatten();
            !text.starts_with(['\r', '\n'])
                || marks.any(|mark| mark["type"] == "link" || mark["type"] == "code")
        });
        if continues {
            push(edge(space), &indented(space));
        } else {
            push(edge(space), space);
        }
    }
    parts
        .into_iter()
        .map(|(marks, text)| json!({"type": "text", "text": text, "marks": marks}))
        .collect()
}

fn reopen_format(
    marks: &[Value],
    first_name: usize,
    names: &mut Vec<(String, String)>,
) -> (String, String, usize) {
    let text = placeholder(names, String::new());
    let node = json!({"type": "doc", "content": [{"type": "paragraph", "content": [
        {"type": "text", "text": text, "marks": marks}
    ]}]});
    let markdown = anlg_tiptap::tiptap_json_to_md(&node).unwrap_or_default();
    let (open, close) = markdown.trim_end().split_once(&text).unwrap_or_default();
    let [open, close] =
        [open, close].map(|part| insert_names(part.to_owned(), &names[first_name..]));
    let size = close.len() + open.len();
    (placeholder(names, close), placeholder(names, open), size)
}

fn encoded(ch: char) -> String {
    format!("&#{};", ch as u32)
}

fn encode_first(literal: &mut String) {
    if let Some(ch) = literal
        .chars()
        .next()
        .filter(|ch| !ch.is_whitespace() && !ch.is_ascii_punctuation())
    {
        literal.replace_range(..ch.len_utf8(), "");
        let escape = if literal.starts_with('_') { "\\" } else { "" };
        literal.insert_str(0, &(encoded(ch) + escape));
    }
}

fn encode_last(literal: &mut String) {
    if let Some(ch) = literal
        .chars()
        .next_back()
        .filter(|ch| !ch.is_whitespace() && !ch.is_ascii_punctuation())
    {
        literal.truncate(literal.len() - ch.len_utf8());
        if literal.ends_with('_') && !literal.ends_with(r"\_") {
            literal.insert(literal.len() - 1, '\\');
        }
        literal.push_str(&encoded(ch));
    }
}

fn escape_attributes(node: &mut Value, names: &mut Vec<(String, String)>) {
    let Some(attributes) = node["attrs"].as_object_mut() else {
        return;
    };
    for (name, value) in attributes {
        let Some(text) = value.as_str().filter(|text| !text.is_empty()) else {
            continue;
        };
        let literal = match name.as_str() {
            "href" | "src" => literal_target(text),
            "alt" | "title" => text
                .split('&')
                .map(escape_markdown)
                .collect::<Vec<_>>()
                .join("&amp;")
                .replace('\n', "&#10;")
                .replace('"', "\\\""),
            _ => continue,
        };
        *value = json!(placeholder(names, literal));
    }
}

fn literal_target(url: &str) -> String {
    let target = TARGET.replace_all(url, |found: &regex::Captures<'_>| {
        let found = &found[0];
        if let Some(entity) = found.strip_prefix('&') {
            format!("&amp;{entity}")
        } else if found.contains(char::is_control) {
            found.chars().map(encoded).collect()
        } else {
            format!("\\{found}")
        }
    });
    if url.contains(char::is_whitespace) {
        format!("<{target}>")
    } else {
        target.into_owned()
    }
}

fn escape_label(text: &str) -> String {
    let escaped = escape_markdown(text);
    if escaped == text {
        return escaped;
    }
    WEB_ADDRESS
        .replace_all(&escaped, |address: &regex::Captures| {
            address[0].replace(':', "\\:").replace('.', "\\.")
        })
        .into_owned()
}

fn literal_address(text: &str, target: &str) -> String {
    if text.contains(';') || !text.starts_with(['h', 'H']) {
        format!("[{}]({})", escape_label(text), literal_target(target))
    } else {
        format!("<{target}>")
    }
}

const STAR_KEYCAP: &str = "*\u{fe0f}\u{20e3}";
const WIDE_BRACKETS: [&str; 10] = [
    "（）", "［］", "｛｝", "＜＞", "「」", "『』", "【】", "〈〉", "《》", "〔〕",
];

fn address_length(text: &str) -> usize {
    let mut open = Vec::new();
    let mut open_wide = Vec::new();
    let mut length = 0;
    for (index, ch) in text.char_indices() {
        match ch {
            '(' | '[' => open.push(ch),
            ')' if open.pop() != Some('(') => break,
            ']' if open.pop() != Some('[') => break,
            '<' | '>' | '"' => break,
            _ if ch.is_whitespace() || ch.is_control() => break,
            _ => {}
        }
        let touches = length > 0 && length == index;
        let continues = if ch.is_ascii() {
            !"([!,.:;?'*~`".contains(ch) || (touches && text[index..].starts_with(STAR_KEYCAP))
        } else if let Some(pair) = WIDE_BRACKETS.iter().find(|pair| pair.contains(ch)) {
            if pair.starts_with(ch) {
                open_wide.push((pair, touches));
                false
            } else {
                match open_wide.pop() {
                    Some((open, touched)) if open == pair => touched || touches,
                    _ => {
                        open_wide.clear();
                        false
                    }
                }
            }
        } else {
            ch.is_alphanumeric() || (touches && !PUNCTUATION.is_match(ch.encode_utf8(&mut [0; 4])))
        };
        if continues {
            length = index + ch.len_utf8();
        }
    }
    length
}

fn escape_around_addresses(text: &str, alone: bool) -> String {
    let escaped = escape_markdown(text);
    if (alone && escaped == text) || !WEB_ADDRESS.is_match(text) {
        return escaped;
    }
    let mut escaped = String::new();
    let mut from = 0;
    let mut end = 0;
    while let Some(prefix) = WEB_ADDRESS.find_at(text, from) {
        from = prefix.end();
        let has_scheme = prefix.as_str().ends_with('/');
        let before = text[..prefix.start()].chars().next_back();
        let starts_address = before.is_none_or(|ch| {
            if has_scheme {
                !ch.is_ascii_alphabetic()
            } else {
                ch.is_whitespace() || "(*_~".contains(ch)
            }
        });
        if !starts_address {
            continue;
        }
        let length = address_length(&text[from..]);
        if length > 0 {
            from += length;
            let url = &text[prefix.start()..from];
            let scheme = if has_scheme { "" } else { "http://" };
            escaped.push_str(&escape_markdown(&text[end..prefix.start()]));
            escaped.push_str(&literal_address(url, &format!("{scheme}{url}")));
            end = from;
        }
    }
    escaped.push_str(&escape_markdown(&text[end..]));
    escaped
}

fn replace_embeds_with_names(
    node: &mut Value,
    format: Format,
    names: &mut Vec<(String, String)>,
    spare: &mut usize,
) {
    let markup = !matches!(format, Format::Text | Format::Org) && node["type"] != "codeBlock";
    let in_line = node["type"] == "paragraph" || node["type"] == "heading";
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
        while markup
            && children
                .last()
                .is_some_and(|child| child["type"] == "hardBreak")
        {
            children.pop();
        }
        let mut nodes = std::mem::take(children).into_iter().peekable();
        let mut edge = FormatEdge::None;
        while let Some(mut child) = nodes.next() {
            if format == Format::Org {
                keep_addresses(&mut child, names);
            }
            let before = std::mem::replace(&mut edge, FormatEdge::of(&child, true, format));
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
            } else if let Some(text) = mention_text(&child, before, nodes.peek(), format, names) {
                children.extend(text);
            } else if markup && child["type"] == "text" {
                children.extend(typed_text(
                    child,
                    before,
                    nodes.peek(),
                    format,
                    names,
                    spare,
                ));
            } else {
                replace_embeds_with_names(&mut child, format, names, spare);
                if markup && child["type"] == "image" {
                    escape_attributes(&mut child, names);
                    if !in_line {
                        child = json!({"type": "paragraph", "content": [child]});
                    }
                }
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
    previous: FormatEdge,
    next: Option<&Value>,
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
        let mut name = escape_markdown(name);
        if marks.is_empty() {
            let after = next.map_or(FormatEdge::None, |next| FormatEdge::of(next, false, format));
            if leading == 0 && FormatEdge::None.is_unclear_beside(previous) {
                encode_first(&mut name);
            }
            if trailing == 0 && FormatEdge::None.is_unclear_beside(after) {
                encode_last(&mut name);
            }
        }
        literal(name, marks)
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
        let starts_block = (index == 0 && "#+-=>(|:".contains(ch))
            || (index > 0
                && index == digits
                && ".)".contains(ch)
                && text[index + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace));
        let ends_text = "!#".contains(ch) && index + 1 == text.len();
        let rest = &text[index + ch.len_utf8()..];
        let harmless = match ch {
            '_' => {
                text[..index].ends_with(char::is_alphanumeric)
                    && rest.starts_with(char::is_alphanumeric)
            }
            '&' => rest.starts_with(char::is_whitespace),
            _ => false,
        };
        if starts_block || ends_text || ("\\`*_[]<&~".contains(ch) && !harmless) {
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
