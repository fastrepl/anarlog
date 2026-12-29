use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd,
    TextMergeStream,
};
use typst::syntax::link_prefix;

use super::utils::{escape_typst_literal, escape_typst_string, escape_typst_text, open_typst_link};

const MAX_LIST_NESTING: usize = 16;
const FONT_SIZE: f64 = 10.5;
const LEFT_MARGIN_TO_PAGE_EDGE: f64 = 532.0;

fn heading_level_to_equals(level: HeadingLevel) -> &'static str {
    match level {
        HeadingLevel::H1 => "=",
        HeadingLevel::H2 => "==",
        HeadingLevel::H3 => "===",
        HeadingLevel::H4 => "====",
        HeadingLevel::H5 => "=====",
        HeadingLevel::H6 => "======",
    }
}

fn alignment_to_typst(alignment: Alignment) -> &'static str {
    match alignment {
        Alignment::Center => "center",
        Alignment::Right => "right",
        Alignment::Left | Alignment::None => "left",
    }
}

fn url_can_break(previous: char, next: char) -> bool {
    if matches!(previous, '(' | '[') {
        false
    } else if next.is_ascii_alphabetic() {
        !previous.is_ascii_alphabetic()
    } else if next.is_ascii_digit() {
        !previous.is_ascii_digit()
    } else {
        !previous.is_ascii_alphanumeric()
    }
}

fn lists_that_fit_when_nested(md: &str, options: Options) -> Vec<bool> {
    let lines = md.lines().count() as u64;
    let mut fits = Vec::new();
    let mut open_lists = 0;
    let mut indents: Vec<f64> = Vec::new();
    let mut font_size = FONT_SIZE;
    let mut unbroken = 0.0;
    let mut previous = ' ';
    for event in Parser::new_ext(md, options) {
        let mut widest: f64 = 0.0;
        match event {
            Event::Start(Tag::List(start)) => {
                if open_lists == 0 {
                    fits.push(true);
                }
                open_lists += 1;
                indents.push(start.map_or(19.0, |number| {
                    let digits = number.saturating_add(lines).to_string().len();
                    16.0 + 7.0 * digits as f64
                }));
            }
            Event::End(TagEnd::List(_)) => {
                open_lists -= 1;
                indents.pop();
            }
            Event::Start(Tag::BlockQuote(_)) => indents.push(12.0),
            Event::End(TagEnd::BlockQuote(_)) => {
                indents.pop();
            }
            Event::Start(Tag::Table(_)) => widest = f64::INFINITY,
            Event::Start(Tag::Heading { .. }) => font_size = 2.0 * FONT_SIZE,
            Event::End(TagEnd::Heading(_)) => font_size = FONT_SIZE,
            Event::Start(Tag::Item | Tag::Paragraph) | Event::SoftBreak | Event::HardBreak => {
                unbroken = 0.0;
            }
            Event::TaskListMarker(_) => unbroken = 2.0 * FONT_SIZE,
            Event::Text(text) | Event::Code(text) if open_lists > 0 => {
                unbroken += FONT_SIZE;
                let mut url_end = 0;
                for (at, ch) in text.char_indices() {
                    if at >= url_end
                        && let Some(url) = text[at..]
                            .strip_prefix("http://")
                            .or_else(|| text[at..].strip_prefix("https://"))
                        && url.starts_with(|first: char| first.is_ascii_alphabetic())
                    {
                        url_end = at + link_prefix(&text[at..]).0.len();
                    }
                    let width = font_size
                        * match ch {
                            ' ' | '\t' | '\n' => 0.0,
                            'm' | 'w' => 1.0,
                            'a'..='z' | '0'..='9' | '_' | '.' | '-' | '/' => 0.68,
                            '!'..='~' => 1.0,
                            _ => 1.3,
                        };
                    let can_break = matches!(ch, ' ' | '\t' | '\n')
                        || matches!(ch, '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7a3}')
                            && previous.is_alphanumeric()
                        || at < url_end && url_can_break(previous, ch);
                    unbroken = if can_break { width } else { unbroken + width };
                    widest = widest.max(unbroken);
                    previous = ch;
                }
            }
            _ => {}
        }
        if open_lists > 0
            && (indents.len() > MAX_LIST_NESTING
                || indents.iter().sum::<f64>() + widest > LEFT_MARGIN_TO_PAGE_EDGE)
            && let Some(fits) = fits.last_mut()
        {
            *fits = false;
        }
    }
    fits
}

pub fn markdown_to_typst(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut fits_when_nested = lists_that_fit_when_nested(md, options).into_iter();
    let mut split_nested_lists = false;
    let parser = TextMergeStream::new(Parser::new_ext(md, options));
    let mut result = String::new();
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut table_column: usize = 0;
    let mut in_table_header = false;
    let mut in_code_block = false;
    let mut link_depth = 0;
    let mut code_block_close = String::from("\", block: true)");

    for event in parser {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                result.push_str(heading_level_to_equals(level));
                result.push(' ');
            }
            Event::End(TagEnd::Heading(_)) => {
                result.push_str("\n\n");
            }
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                result.push_str("\n\n");
            }
            Event::Start(Tag::Strong) => result.push_str("#strong["),
            Event::End(TagEnd::Strong) => result.push(']'),
            Event::Start(Tag::Emphasis) => result.push_str("#emph["),
            Event::End(TagEnd::Emphasis) => result.push(']'),
            Event::Start(Tag::Strikethrough) => result.push_str("#strike["),
            Event::End(TagEnd::Strikethrough) => result.push(']'),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                if link_depth == 0 {
                    let scheme = if link_type == LinkType::Email {
                        "mailto:"
                    } else {
                        ""
                    };
                    result.push_str(&open_typst_link(&format!("{scheme}{dest_url}")));
                }
                link_depth += 1;
            }
            Event::End(TagEnd::Link) => {
                link_depth -= 1;
                if link_depth == 0 {
                    result.push(']');
                }
            }
            Event::Start(Tag::List(start_num)) => {
                if list_stack.is_empty() {
                    split_nested_lists = fits_when_nested.next().unwrap_or(false);
                } else if split_nested_lists && !result.ends_with('\n') {
                    result.push('\n');
                }
                list_stack.push(start_num);
            }
            Event::End(TagEnd::List(_)) => {
                list_stack.pop();
                if list_stack.is_empty() {
                    result.push('\n');
                }
            }
            Event::Start(Tag::Item) => {
                let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                if let Some(Some(num)) = list_stack.last_mut() {
                    result.push_str(&format!("{}{}. ", indent, num));
                    *num += 1;
                } else {
                    result.push_str(&format!("{}- ", indent));
                }
            }
            Event::End(TagEnd::Item) => {
                result.push('\n');
            }
            Event::TaskListMarker(checked) => {
                result.push_str(if checked {
                    "#sym.ballot.check "
                } else {
                    "#sym.ballot "
                });
            }
            Event::Start(Tag::BlockQuote(_)) => {
                result.push_str("#quote(block: true)[\n");
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                result.push_str("]\n\n");
            }
            Event::Code(text) => {
                result.push_str("#raw(\"");
                result.push_str(&escape_typst_literal(&text));
                result.push_str("\")");
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code_block = true;
                code_block_close = match kind {
                    CodeBlockKind::Fenced(lang) => match lang.split_whitespace().next() {
                        Some(lang) if !lang.is_empty() => {
                            format!("\", lang: \"{}\", block: true)", escape_typst_literal(lang))
                        }
                        _ => "\", block: true)".to_string(),
                    },
                    _ => "\", block: true)".to_string(),
                };
                result.push_str("\n#raw(\"");
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                result.push_str(&code_block_close);
                result.push_str("\n\n");
            }
            Event::Start(Tag::Table(alignments)) => {
                table_alignments = alignments;
                table_column = 0;
                let aligns = table_alignments
                    .iter()
                    .map(|a| format!("{},", alignment_to_typst(*a)))
                    .collect::<Vec<_>>()
                    .join(" ");
                result.push_str(&format!(
                    "\n#table(\n  columns: {},\n  align: (col, row) => ({}).at(col),\n  inset: (x: 8pt, y: 5.5pt),\n  stroke: none,\n",
                    table_alignments.len(),
                    aligns
                ));
            }
            Event::End(TagEnd::Table) => {
                result.push_str("  table.hline(stroke: 0.5pt + hairline),\n)\n\n");
                table_alignments.clear();
            }
            Event::Start(Tag::TableHead) => {
                in_table_header = true;
                table_column = 0;
                result.push_str("  table.header(\n");
            }
            Event::End(TagEnd::TableHead) => {
                in_table_header = false;
                result.push_str("  ),\n  table.hline(stroke: 0.5pt + hairline),\n");
            }
            Event::Start(Tag::TableRow) => {
                table_column = 0;
            }
            Event::End(TagEnd::TableRow) => {}
            Event::Start(Tag::TableCell) => {
                let align = table_alignments
                    .get(table_column)
                    .map(|a| alignment_to_typst(*a))
                    .unwrap_or("left");
                table_column += 1;
                if in_table_header {
                    result.push_str(&format!(
                        "    table.cell(fill: surface, align: {})[*",
                        align
                    ));
                } else {
                    result.push_str(&format!("  table.cell(align: {})[", align));
                }
            }
            Event::End(TagEnd::TableCell) => {
                if in_table_header {
                    result.push_str("*],\n");
                } else {
                    result.push_str("],\n");
                }
            }
            Event::Text(text) => {
                if in_code_block {
                    result.push_str(&escape_typst_literal(&text));
                } else if link_depth > 0 {
                    result.push_str(&escape_typst_text(&text));
                } else {
                    result.push_str(&escape_typst_string(&text));
                }
            }
            Event::SoftBreak => result.push('\n'),
            Event::HardBreak => result.push_str("\\\n"),
            Event::Rule => {
                result.push_str("\n#line(length: 100%, stroke: 0.5pt + hairline)\n\n");
            }
            _ => {}
        }
    }

    result.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::markdown_to_typst;
    use crate::typst::compile_to_pdf;

    #[test]
    fn single_column_table_uses_array() {
        let out = markdown_to_typst("| Status |\n| --- |\n| Done |");
        assert!(out.contains("(left,).at(col)"), "{out}");
    }

    #[test]
    fn image_alt_text_is_kept() {
        let out = markdown_to_typst("See ![the diagram](https://x/img.png \"t\") now");
        assert!(out.contains("the diagram"), "{out}");
    }

    #[test]
    fn hash_in_link_url_is_escaped() {
        let out = markdown_to_typst("[t](https://x/p#frag)");
        assert!(out.contains("\\u{23}frag"), "{out}");
    }

    #[test]
    fn fence_metadata_uses_first_token() {
        let out = markdown_to_typst("```rust title=main.rs\nfn main() {}\n```");
        assert!(out.contains("lang: \"rust\""), "{out}");
    }

    #[test]
    fn checked_and_unchecked_tasks_compile() {
        let out = markdown_to_typst(
            "行动项：\n\n- [x] 李明：发送会议纪要\n- [ ] 王芳：确认报价 #2\n\n下次会议：周三",
        );
        compile_to_pdf(&out).unwrap();
        assert_eq!(
            out,
            "行动项：\n\n- #sym.ballot.check 李明：发送会议纪要\n- #sym.ballot 王芳：确认报价 \\#2\n\n下次会议：周三"
        );
    }
}
