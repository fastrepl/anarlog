use std::sync::Arc;

use super::{
    document::{Document, NodeRef},
    model::Mapping,
    sequence::Measured,
};

pub const ANCHOR_BLOCK_SEPARATOR: &str = "\n";
pub const ANCHOR_LEAF_TEXT: &str = "\u{fffc}";
pub const ANCHOR_CONTEXT_LENGTH: usize = 64;
pub const MAX_ANCHOR_QUOTE_LENGTH: usize = 1024;
pub const MAX_ANCHOR_EXACT_BYTES: usize = 4096;
pub const MAX_ANCHOR_CONTEXT_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentAnchor {
    pub quote_exact: String,
    pub quote_prefix: String,
    pub quote_suffix: String,
    pub from_hint: Option<usize>,
    pub to_hint: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedAnchorRange {
    pub from: usize,
    pub to: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCommentAnchor {
    pub comment_id: Arc<str>,
    pub from: usize,
    pub to: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorCommentEvent {
    CommentSelectionRequested(CommentAnchor),
    AnchorClicked {
        comment_ids: Vec<Arc<str>>,
        position: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorExternalEvent {
    Changed { revision: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionSegmentKind {
    Text,
    Separator,
    Leaf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionSegment {
    pub kind: ProjectionSegmentKind,
    pub pos_start: usize,
    pub pos_end: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub utf16_start: usize,
    pub utf16_end: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentTextProjection {
    pub text: String,
    pub segments: Vec<ProjectionSegment>,
}

impl DocumentTextProjection {
    pub fn build(document: &Document) -> Self {
        fn is_inline_leaf(node: &NodeRef) -> bool {
            matches!(
                node.kind(),
                "hardBreak" | "appLink" | "mention-@" | "attachment"
            )
        }

        fn visit(
            node: &NodeRef,
            pos: usize,
            first: &mut bool,
            text: &mut String,
            utf16_len: &mut usize,
            segments: &mut Vec<ProjectionSegment>,
        ) {
            if let Some(node_text) = &node.text {
                let units = node_text.units();
                if units > 0 {
                    let s = node_text.as_string();
                    let byte_start = text.len();
                    let utf16_start = *utf16_len;
                    text.push_str(&s);
                    *utf16_len += units;
                    segments.push(ProjectionSegment {
                        kind: ProjectionSegmentKind::Text,
                        pos_start: pos,
                        pos_end: pos + units,
                        byte_start,
                        byte_end: text.len(),
                        utf16_start,
                        utf16_end: *utf16_len,
                    });
                    *first = false;
                }
                return;
            }

            let is_leaf = node.is_atom();
            let is_block = !is_inline_leaf(node);

            if is_block && (is_leaf || node.is_textblock()) {
                if *first {
                    *first = false;
                } else {
                    let byte_start = text.len();
                    let utf16_start = *utf16_len;
                    text.push_str(ANCHOR_BLOCK_SEPARATOR);
                    *utf16_len += ANCHOR_BLOCK_SEPARATOR.encode_utf16().count();
                    segments.push(ProjectionSegment {
                        kind: ProjectionSegmentKind::Separator,
                        pos_start: pos,
                        pos_end: pos,
                        byte_start,
                        byte_end: text.len(),
                        utf16_start,
                        utf16_end: *utf16_len,
                    });
                }
            }

            if is_leaf {
                let byte_start = text.len();
                let utf16_start = *utf16_len;
                text.push_str(ANCHOR_LEAF_TEXT);
                *utf16_len += ANCHOR_LEAF_TEXT.encode_utf16().count();
                segments.push(ProjectionSegment {
                    kind: ProjectionSegmentKind::Leaf,
                    pos_start: pos,
                    pos_end: pos + node.units(),
                    byte_start,
                    byte_end: text.len(),
                    utf16_start,
                    utf16_end: *utf16_len,
                });
                *first = false;
                return;
            }

            let mut child_pos = pos + 1;
            for index in 0..node.children.len() {
                let child = node.children.get(index).expect("child");
                visit(child, child_pos, first, text, utf16_len, segments);
                child_pos += child.units();
            }
        }

        let mut text = String::new();
        let mut utf16_len = 0usize;
        let mut segments = Vec::new();
        let mut first = true;
        let mut pos = 0usize;
        for index in 0..document.root.children.len() {
            let child = document.root.children.get(index).expect("child");
            visit(
                child,
                pos,
                &mut first,
                &mut text,
                &mut utf16_len,
                &mut segments,
            );
            pos += child.units();
        }
        Self { text, segments }
    }

    pub fn byte_index_at(&self, pos: usize) -> usize {
        for segment in &self.segments {
            if pos <= segment.pos_start {
                return segment.byte_start;
            }
            if pos < segment.pos_end {
                if segment.kind == ProjectionSegmentKind::Text {
                    let rel_utf16 = pos - segment.pos_start;
                    let slice = &self.text[segment.byte_start..segment.byte_end];
                    return segment.byte_start + utf16_to_byte_clamped(slice, rel_utf16);
                }
                return segment.byte_start;
            }
        }
        self.text.len()
    }

    pub fn pos_at_byte(&self, byte_index: usize) -> Option<usize> {
        for segment in &self.segments {
            if byte_index < segment.byte_start {
                return Some(segment.pos_start);
            }
            if byte_index >= segment.byte_start && byte_index < segment.byte_end {
                if segment.kind == ProjectionSegmentKind::Text {
                    let rel_utf16 = self.text[segment.byte_start..byte_index]
                        .encode_utf16()
                        .count();
                    return Some(segment.pos_start + rel_utf16);
                }
                return Some(segment.pos_start);
            }
        }
        self.segments.last().map(|segment| segment.pos_end)
    }

    pub fn end_pos_at_byte(&self, byte_index: usize) -> Option<usize> {
        for segment in self.segments.iter().rev() {
            if byte_index > segment.byte_end {
                return Some(segment.pos_end);
            }
            if byte_index > segment.byte_start && byte_index <= segment.byte_end {
                if segment.kind == ProjectionSegmentKind::Text {
                    let rel_utf16 = self.text[segment.byte_start..byte_index]
                        .encode_utf16()
                        .count();
                    return Some(segment.pos_start + rel_utf16);
                }
                return Some(segment.pos_end);
            }
        }
        self.segments.first().map(|segment| segment.pos_start)
    }

    pub fn is_separator_at_byte(&self, byte_index: usize) -> bool {
        self.segments.iter().any(|segment| {
            segment.kind == ProjectionSegmentKind::Separator
                && byte_index >= segment.byte_start
                && byte_index < segment.byte_end
        })
    }
}

fn utf16_to_byte_clamped(text: &str, target_utf16: usize) -> usize {
    let mut utf16 = 0usize;
    for (byte, ch) in text.char_indices() {
        if utf16 >= target_utf16 {
            return byte;
        }
        let next = utf16 + ch.len_utf16();
        if next > target_utf16 {
            return byte;
        }
        utf16 = next;
    }
    text.len()
}

fn slice_prefix_context(before: &str) -> String {
    let mut utf16 = 0usize;
    let mut bytes = 0usize;
    let mut start = before.len();
    for (idx, ch) in before.char_indices().rev() {
        let ch_u16 = ch.len_utf16();
        let ch_b = ch.len_utf8();
        if utf16 + ch_u16 > ANCHOR_CONTEXT_LENGTH || bytes + ch_b > MAX_ANCHOR_CONTEXT_BYTES {
            break;
        }
        utf16 += ch_u16;
        bytes += ch_b;
        start = idx;
    }
    before[start..].to_owned()
}

fn slice_suffix_context(after: &str) -> String {
    let mut utf16 = 0usize;
    let mut bytes = 0usize;
    let mut end = 0usize;
    for (idx, ch) in after.char_indices() {
        let ch_u16 = ch.len_utf16();
        let ch_b = ch.len_utf8();
        if utf16 + ch_u16 > ANCHOR_CONTEXT_LENGTH || bytes + ch_b > MAX_ANCHOR_CONTEXT_BYTES {
            break;
        }
        utf16 += ch_u16;
        bytes += ch_b;
        end = idx + ch_b;
    }
    after[..end].to_owned()
}

fn common_suffix_len(left: &str, right: &str) -> usize {
    let mut matched = 0usize;
    for (a, b) in left.chars().rev().zip(right.chars().rev()) {
        if a != b {
            break;
        }
        matched += a.len_utf16();
    }
    matched
}

fn common_prefix_len(left: &str, right: &str) -> usize {
    let mut matched = 0usize;
    for (a, b) in left.chars().zip(right.chars()) {
        if a != b {
            break;
        }
        matched += a.len_utf16();
    }
    matched
}

pub fn capture_comment_anchor(
    document: &Document,
    from: usize,
    to: usize,
) -> Option<CommentAnchor> {
    let max_pos = document.units();
    let clamped_from = from.min(max_pos);
    let clamped_to = to.min(max_pos);
    if clamped_from >= clamped_to {
        return None;
    }

    let projection = DocumentTextProjection::build(document);
    let mut start_byte = projection.byte_index_at(clamped_from);
    let mut end_byte = projection.byte_index_at(clamped_to);
    if start_byte >= end_byte {
        return None;
    }

    let sep_len = ANCHOR_BLOCK_SEPARATOR.len();
    while start_byte < end_byte && projection.is_separator_at_byte(start_byte) {
        start_byte += sep_len;
    }
    while end_byte > start_byte
        && end_byte >= sep_len
        && projection.is_separator_at_byte(end_byte - sep_len)
    {
        end_byte -= sep_len;
    }
    if start_byte >= end_byte {
        return None;
    }

    let quote_exact = &projection.text[start_byte..end_byte];
    if quote_exact.is_empty()
        || quote_exact.encode_utf16().count() > MAX_ANCHOR_QUOTE_LENGTH
        || quote_exact.len() > MAX_ANCHOR_EXACT_BYTES
    {
        return None;
    }
    if quote_exact.replace(ANCHOR_LEAF_TEXT, "").trim().is_empty() {
        return None;
    }

    let quote_prefix = slice_prefix_context(&projection.text[..start_byte]);
    let quote_suffix = slice_suffix_context(&projection.text[end_byte..]);

    let (from_hint, to_hint) = match (
        projection.pos_at_byte(start_byte),
        projection.end_pos_at_byte(end_byte),
    ) {
        (Some(f), Some(t)) if f >= 1 && t > f => (Some(f), Some(t)),
        _ => (None, None),
    };

    Some(CommentAnchor {
        quote_exact: quote_exact.to_owned(),
        quote_prefix,
        quote_suffix,
        from_hint,
        to_hint,
    })
}

pub fn resolve_comment_anchor(
    document: &Document,
    anchor: &CommentAnchor,
    current_revision: Option<u64>,
    snapshot_revision: Option<u64>,
) -> Option<ResolvedAnchorRange> {
    if anchor.quote_exact.is_empty() {
        return None;
    }
    let projection = DocumentTextProjection::build(document);
    resolve_comment_anchor_in_projection(
        document,
        &projection,
        anchor,
        current_revision,
        snapshot_revision,
    )
}

pub fn resolve_comment_anchor_in_projection(
    document: &Document,
    projection: &DocumentTextProjection,
    anchor: &CommentAnchor,
    current_revision: Option<u64>,
    snapshot_revision: Option<u64>,
) -> Option<ResolvedAnchorRange> {
    if anchor.quote_exact.is_empty() {
        return None;
    }

    if let (Some(current), Some(snapshot)) = (current_revision, snapshot_revision)
        && current == snapshot
        && let (Some(from_hint), Some(to_hint)) = (anchor.from_hint, anchor.to_hint)
        && from_hint >= 1
        && to_hint <= document.units()
        && from_hint < to_hint
    {
        let start_byte = projection.byte_index_at(from_hint);
        let end_byte = projection.byte_index_at(to_hint);
        if start_byte < end_byte
            && projection
                .text
                .get(start_byte..end_byte)
                .is_some_and(|slice| slice == anchor.quote_exact)
        {
            return Some(ResolvedAnchorRange {
                from: from_hint,
                to: to_hint,
            });
        }
    }

    let mut matches = Vec::new();
    let mut cursor = 0usize;
    while cursor <= projection.text.len() {
        let Some(rel) = projection.text[cursor..].find(&anchor.quote_exact) else {
            break;
        };
        let found = cursor + rel;
        matches.push(found);
        let Some(first_char) = projection.text[found..].chars().next() else {
            break;
        };
        cursor = found + first_char.len_utf8();
    }

    if matches.is_empty() {
        return None;
    }

    let quote_len = anchor.quote_exact.len();
    let chosen_byte = if matches.len() == 1 {
        matches[0]
    } else {
        let mut best_score = 0usize;
        let mut best_index: Option<usize> = None;
        let mut tied = false;
        for start in matches {
            let before = &projection.text[..start];
            let after = &projection.text[start + quote_len..];
            let score = common_suffix_len(before, &anchor.quote_prefix)
                + common_prefix_len(after, &anchor.quote_suffix);
            if best_index.is_none() || score > best_score {
                best_score = score;
                best_index = Some(start);
                tied = false;
            } else if score == best_score {
                tied = true;
            }
        }
        if tied {
            return None;
        }
        best_index?
    };

    let from = projection.pos_at_byte(chosen_byte)?;
    let to = projection.end_pos_at_byte(chosen_byte + quote_len)?;
    (from >= 1 && to > from).then_some(ResolvedAnchorRange { from, to })
}

pub fn resolve_comment_anchors<'a>(
    document: &Document,
    current_revision: Option<u64>,
    items: impl IntoIterator<Item = (Arc<str>, &'a CommentAnchor, Option<u64>)>,
) -> Vec<ResolvedCommentAnchor> {
    let projection = DocumentTextProjection::build(document);
    let mut resolved = Vec::new();
    for (comment_id, anchor, snapshot_revision) in items {
        if let Some(range) = resolve_comment_anchor_in_projection(
            document,
            &projection,
            anchor,
            current_revision,
            snapshot_revision,
        ) {
            resolved.push(ResolvedCommentAnchor {
                comment_id,
                from: range.from,
                to: range.to,
            });
        }
    }
    resolved.sort_by_key(|anchor| (anchor.from, anchor.to));
    resolved
}

pub fn remap_anchors_through_mapping(
    anchors: &[ResolvedCommentAnchor],
    mapping: &Mapping,
) -> Vec<ResolvedCommentAnchor> {
    let mut remapped: Vec<_> = anchors
        .iter()
        .filter_map(|anchor| {
            mapping
                .map_anchor(anchor.from..anchor.to)
                .map(|range| ResolvedCommentAnchor {
                    comment_id: anchor.comment_id.clone(),
                    from: range.start,
                    to: range.end,
                })
        })
        .collect();
    remapped.sort_by_key(|anchor| (anchor.from, anchor.to));
    remapped
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::editor::model::{EditorModel, Selection};

    fn doc(content: Value) -> Document {
        Document::parse(
            json!({"type": "doc", "content": content})
                .to_string()
                .into(),
        )
        .unwrap()
    }

    fn p(text: &str) -> Value {
        if text.is_empty() {
            json!({"type": "paragraph"})
        } else {
            json!({"type": "paragraph", "content": [{"type": "text", "text": text}]})
        }
    }

    #[test]
    fn captures_and_resolves_text_and_cjk_emoji_utf16_positions() {
        let document = doc(json!([p("Alpha 🚀 beta 한국어 gamma"), p("Second line")]));
        let projection = DocumentTextProjection::build(&document);
        assert_eq!(projection.text, "Alpha 🚀 beta 한국어 gamma\nSecond line");

        // "Alpha " = 6 UTF-16 units; "🚀" = 2 UTF-16 units; " beta " = 6; "한국어" = 3
        // Inside first paragraph (opens at 0, text starts at 1):
        // "🚀 beta 한국어" spans [1 + 6, 1 + 6 + 2 + 6 + 3) = [7, 18)
        let anchor = capture_comment_anchor(&document, 7, 18).expect("anchor");
        assert_eq!(anchor.quote_exact, "🚀 beta 한국어");
        assert_eq!(anchor.quote_prefix, "Alpha ");
        assert_eq!(anchor.quote_suffix, " gamma\nSecond line");
        assert_eq!(anchor.from_hint, Some(7));
        assert_eq!(anchor.to_hint, Some(18));

        let resolved_fast = resolve_comment_anchor(&document, &anchor, Some(3), Some(3)).unwrap();
        assert_eq!(resolved_fast, ResolvedAnchorRange { from: 7, to: 18 });

        let resolved_fallback =
            resolve_comment_anchor(&document, &anchor, Some(4), Some(3)).unwrap();
        assert_eq!(resolved_fallback, ResolvedAnchorRange { from: 7, to: 18 });
    }

    #[test]
    fn preserves_hard_break_leaf_and_inline_atoms_as_fffc() {
        let document = doc(json!([
            {
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Line 1"},
                    {"type": "hardBreak"},
                    {"type": "text", "text": "Line 2"},
                    {"type": "mention-@", "attrs": {"id": "u1", "label": "Alice"}},
                    {"type": "text", "text": " end"}
                ]
            }
        ]));
        let projection = DocumentTextProjection::build(&document);
        assert_eq!(projection.text, "Line 1\u{fffc}Line 2\u{fffc} end");
        // Selection covering just the hardBreak leaf (pos 7..8) is rejected.
        assert!(capture_comment_anchor(&document, 7, 8).is_none());
        // Selection covering "Line 1" + hardBreak + "Line 2" succeeds and resolves back.
        let anchor = capture_comment_anchor(&document, 1, 14).expect("anchor");
        assert_eq!(anchor.quote_exact, "Line 1\u{fffc}Line 2");
        let resolved = resolve_comment_anchor(&document, &anchor, None, None).unwrap();
        assert_eq!(resolved, ResolvedAnchorRange { from: 1, to: 14 });
    }

    #[test]
    fn trims_boundary_block_separators_but_preserves_code_block_newlines() {
        let document = doc(json!([
            p("First"),
            {
                "type": "codeBlock",
                "content": [{"type": "text", "text": "\nlet x = 1;\nlet y = 2;\n"}]
            },
            p("Last")
        ]));
        // Cross-block selection starting at end of "First" (pos 6) into codeBlock
        // includes the block separator between First and codeBlock, which should be trimmed,
        // while the real leading/trailing `\n` inside the codeBlock stays intact.
        // First: 0..7 (text 1..6); codeBlock: 7..32 (text 8..31, len 23); Last: 32..38 (text 33..37).
        // Selection 6..32 spans both boundary block separators, which are trimmed while preserving
        // the real leading and trailing `\n` inside the codeBlock.
        let anchor = capture_comment_anchor(&document, 6, 32).expect("anchor");
        assert_eq!(anchor.quote_exact, "\nlet x = 1;\nlet y = 2;\n");
        assert_eq!(anchor.from_hint, Some(8));
        assert_eq!(anchor.to_hint, Some(31));
    }

    #[test]
    fn rejects_empty_leaf_only_and_oversized_quotes() {
        let long_ascii = "a".repeat(MAX_ANCHOR_QUOTE_LENGTH + 1);
        let document = doc(json!([
            p("   "),
            {"type": "horizontalRule"},
            p(&long_ascii),
            p(&"🚀".repeat(600))
        ]));
        // Whitespace-only
        assert!(capture_comment_anchor(&document, 1, 4).is_none());
        // Block atom leaf only (horizontalRule at pos 5..6)
        assert!(capture_comment_anchor(&document, 5, 6).is_none());
        // Over 1024 UTF-16 code units
        let long_start = 7;
        assert!(
            capture_comment_anchor(
                &document,
                long_start,
                long_start + MAX_ANCHOR_QUOTE_LENGTH + 1
            )
            .is_none()
        );
        // Exactly 1024 ASCII chars is accepted
        assert!(
            capture_comment_anchor(&document, long_start, long_start + MAX_ANCHOR_QUOTE_LENGTH)
                .is_some()
        );
    }

    #[test]
    fn clamps_prefix_and_suffix_to_utf16_and_utf8_byte_bounds() {
        // 100 3-byte CJK chars = 300 bytes (> 256) and 100 UTF-16 units (> 64).
        let prefix_src = "한".repeat(100);
        let suffix_src = "🚀".repeat(100);
        let text = format!("{prefix_src}TARGET{suffix_src}");
        let document = doc(json!([p(&text)]));
        let target_from = 1 + prefix_src.encode_utf16().count();
        let target_to = target_from + "TARGET".len();
        let anchor = capture_comment_anchor(&document, target_from, target_to).expect("anchor");
        assert_eq!(anchor.quote_exact, "TARGET");
        assert!(anchor.quote_prefix.encode_utf16().count() <= ANCHOR_CONTEXT_LENGTH);
        assert!(anchor.quote_prefix.len() <= MAX_ANCHOR_CONTEXT_BYTES);
        assert_eq!(anchor.quote_prefix.chars().count(), 64);
        assert!(anchor.quote_suffix.encode_utf16().count() <= ANCHOR_CONTEXT_LENGTH);
        assert!(anchor.quote_suffix.len() <= MAX_ANCHOR_CONTEXT_BYTES);
        // Each emoji is 2 UTF-16 units & 4 bytes -> 32 emojis = 64 UTF-16 units, 128 bytes.
        assert_eq!(anchor.quote_suffix.chars().count(), 32);
    }

    #[test]
    fn disambiguates_duplicate_quotes_with_context_and_returns_none_on_ties() {
        let document = doc(json!([
            p("alpha ship beta"),
            p("gamma ship delta"),
            p("same ship same"),
            p("same ship same")
        ]));
        // Unique context picks the second "ship"
        let second = CommentAnchor {
            quote_exact: "ship".into(),
            quote_prefix: "gamma ".into(),
            quote_suffix: " delta".into(),
            from_hint: None,
            to_hint: None,
        };
        let resolved = resolve_comment_anchor(&document, &second, None, None).unwrap();
        let projection = DocumentTextProjection::build(&document);
        let start_b = projection.byte_index_at(resolved.from);
        let end_b = projection.byte_index_at(resolved.to);
        assert_eq!(&projection.text[start_b..end_b], "ship");
        assert!(projection.text[..start_b].ends_with("gamma "));

        // Tied context on the two identical "same ship same" lines returns None
        let ambiguous = CommentAnchor {
            quote_exact: "ship".into(),
            quote_prefix: "same ".into(),
            quote_suffix: " same".into(),
            from_hint: None,
            to_hint: None,
        };
        assert!(resolve_comment_anchor(&document, &ambiguous, None, None).is_none());
    }

    #[test]
    fn fast_path_hint_requires_matching_revision_and_text() {
        let document = doc(json!([p("repeat"), p("repeat")]));
        // Ambiguous without hint, so only the fast-path can resolve it when revisions match.
        let anchor = CommentAnchor {
            quote_exact: "repeat".into(),
            quote_prefix: String::new(),
            quote_suffix: String::new(),
            from_hint: Some(9),
            to_hint: Some(15),
        };
        assert_eq!(
            resolve_comment_anchor(&document, &anchor, Some(5), Some(5)),
            Some(ResolvedAnchorRange { from: 9, to: 15 })
        );
        // Revision mismatch disables fast path -> falls back to context search -> tie -> None.
        assert!(resolve_comment_anchor(&document, &anchor, Some(6), Some(5)).is_none());
    }

    #[test]
    fn remaps_anchors_through_editor_model_mapping() {
        let document = doc(json!([p("Hello brave new world")]));
        let mut model = EditorModel::new(document);
        // Anchor on "brave" (pos 7..12)
        let anchors = vec![ResolvedCommentAnchor {
            comment_id: "c1".into(),
            from: 7,
            to: 12,
        }];
        // Insert "very " before "Hello" (at pos 1)
        model.select(Selection::caret(1));
        model.replace(1..1, "very ").unwrap();
        let mapping = model.last_mapping.clone().unwrap();
        let shifted = remap_anchors_through_mapping(&anchors, &mapping);
        assert_eq!(shifted.len(), 1);
        assert_eq!((shifted[0].from, shifted[0].to), (12, 17));

        // Delete across the entire anchored word -> anchor is dropped
        model.replace(11..18, "").unwrap();
        let delete_mapping = model.last_mapping.clone().unwrap();
        let deleted = remap_anchors_through_mapping(&shifted, &delete_mapping);
        assert!(deleted.is_empty());
    }
}
