use typst::syntax::link_prefix;

pub(super) fn escape_typst_string(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    let mut copied = 0;
    for (start, _) in s.match_indices("http") {
        let rest = &s[start..];
        if start < copied || !(rest.starts_with("http://") || rest.starts_with("https://")) {
            continue;
        }
        let (url, _) = link_prefix(rest);
        escaped.push_str(&escape_typst_text(&s[copied..start]));
        escaped.push_str(&open_typst_link(url));
        escaped.push_str(&escape_typst_text(url));
        escaped.push(']');
        copied = start + url.len();
    }
    escaped.push_str(&escape_typst_text(&s[copied..]));
    escaped
}

pub(super) fn escape_typst_text(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

pub(super) fn open_typst_link(url: &str) -> String {
    if (1..=8000).contains(&url.len()) {
        format!("#link(\"{}\")[", escape_typst_literal(url))
    } else {
        "#[".to_string()
    }
}

pub(super) fn escape_typst_literal(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('#', "\\u{23}")
}
