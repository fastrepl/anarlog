use markdown::mdast;

pub fn mdast_to_markdown(node: &mdast::Node) -> Result<String, String> {
    let mut node = node.clone();
    escape_code_backslashes(&mut node);

    let md = mdast_util_to_markdown::to_markdown_with_options(
        &node,
        &mdast_util_to_markdown::Options {
            bullet: '-',
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    Ok(unescape_markdown(&md))
}

fn escape_code_backslashes(node: &mut mdast::Node) {
    match node {
        mdast::Node::Code(code) => code.value = code.value.replace('\\', r"\\"),
        mdast::Node::InlineCode(code) => code.value = code.value.replace('\\', r"\\"),
        _ => {
            for child in node.children_mut().into_iter().flatten() {
                escape_code_backslashes(child);
            }
        }
    }
}

fn unescape_markdown(md: &str) -> String {
    let mut result = String::with_capacity(md.len());
    let mut chars = md.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && is_markdown_escapable(next)
        {
            result.push(next);
            chars.next();
            continue;
        }
        result.push(c);
    }

    result
}

fn is_markdown_escapable(c: char) -> bool {
    matches!(
        c,
        '\\' | '`'
            | '*'
            | '_'
            | '{'
            | '}'
            | '['
            | ']'
            | '('
            | ')'
            | '#'
            | '+'
            | '-'
            | '.'
            | '!'
            | '|'
            | '<'
            | '>'
    )
}
