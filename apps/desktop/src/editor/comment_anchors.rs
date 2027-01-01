use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, Weak},
};

use super::{
    clipboard::text_for_range,
    document::{Document, Node, NodeRef},
    model::Mapping,
    sequence::{Measured, Sequence},
};

pub const ANCHOR_BLOCK_SEPARATOR: &str = "\n";
pub const ANCHOR_LEAF_TEXT: &str = "\u{fffc}";
pub const ANCHOR_CONTEXT_LENGTH: usize = 64;
pub const MAX_ANCHOR_QUOTE_LENGTH: usize = 1024;
pub const MAX_ANCHOR_EXACT_BYTES: usize = 4096;
pub const MAX_ANCHOR_CONTEXT_BYTES: usize = 256;
const REMEMBERED_VERSIONS: usize = 128;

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
    pub added: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorCommentEvent {
    CommentSelectionRequested(CommentAnchor),
    AnchorClicked {
        comment_ids: Vec<Arc<str>>,
        position: usize,
    },
    TextInserted(Range<usize>),
    AnchorsRecalled(Range<usize>),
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
        Self::of(&document.root.children)
    }

    fn around(root: &NodeRef, range: &Range<usize>) -> (usize, Self) {
        let mut blocks = &root.children;
        let mut start = 0;
        while let Some((first, _, node)) = blocks.locate(range.start - start) {
            let from = start + blocks.prefix(first);
            let is_leaf = node.text.is_some() || node.is_atom();
            if !is_leaf && from < range.start && range.end < from + node.units() {
                blocks = &node.children;
                start = from + 1;
                continue;
            }
            let last = blocks
                .locate(range.end - 1 - start)
                .map_or(first, |(last, ..)| last);
            let edited = blocks.split(last + 1).0.split(first).1;
            return (from, Self::project(&edited, false));
        }
        (start, Self::default())
    }

    fn of(blocks: &Sequence<NodeRef>) -> Self {
        Self::project(blocks, true)
    }

    fn project(blocks: &Sequence<NodeRef>, mut first: bool) -> Self {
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
        let mut pos = 0usize;
        blocks.visit(&mut |child| {
            visit(
                child,
                pos,
                &mut first,
                &mut text,
                &mut utf16_len,
                &mut segments,
            );
            pos += child.units();
        });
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

    fn units(&self) -> usize {
        self.segments.last().map_or(0, |segment| segment.utf16_end)
    }

    fn unit_at(&self, pos: usize) -> usize {
        let index = self
            .segments
            .partition_point(|segment| segment.pos_start < pos && segment.pos_end <= pos);
        self.segments.get(index).map_or(self.units(), |segment| {
            if segment.kind == ProjectionSegmentKind::Text {
                segment.utf16_start + pos.saturating_sub(segment.pos_start)
            } else {
                segment.utf16_start
            }
        })
    }

    fn pos_at_unit(&self, unit: usize) -> Option<usize> {
        let index = self
            .segments
            .partition_point(|segment| segment.utf16_end <= unit);
        let Some(segment) = self.segments.get(index) else {
            return self.segments.last().map(|segment| segment.pos_end);
        };
        Some(if segment.kind == ProjectionSegmentKind::Text {
            segment.pos_start + unit - segment.utf16_start
        } else {
            segment.pos_start
        })
    }

    fn end_pos_at_unit(&self, unit: usize) -> Option<usize> {
        let index = self
            .segments
            .partition_point(|segment| segment.utf16_start < unit);
        let Some(segment) = index.checked_sub(1).map(|index| &self.segments[index]) else {
            return self.segments.first().map(|segment| segment.pos_start);
        };
        Some(if segment.kind == ProjectionSegmentKind::Text {
            segment.pos_start + unit - segment.utf16_start
        } else {
            segment.pos_end
        })
    }

    fn original_passage(&self, anchor: &CommentAnchor, from: usize) -> Option<Range<usize>> {
        let (before, words) = self.text.split_at(self.byte_index_at(from));
        let after = words.strip_prefix(anchor.quote_exact.as_str())?;
        (slice_prefix_context(before) == anchor.quote_prefix
            && slice_suffix_context(after) == anchor.quote_suffix)
            .then(|| {
                before.len() - anchor.quote_prefix.len()
                    ..self.text.len() - after.len() + anchor.quote_suffix.len()
            })
    }

    fn keeps_words(&self, quote: &str, placed: &ResolvedCommentAnchor) -> bool {
        let shown = self.unit_at(placed.to) - self.unit_at(placed.from);
        placed.added.is_some_and(|added| {
            4 * shown.saturating_sub(added) >= 3 * shown.max(quote.encode_utf16().count())
        })
    }

    fn added_after_match(
        &self,
        held: &ResolvedCommentAnchor,
        found: &ResolvedAnchorRange,
    ) -> Option<usize> {
        let units = |from, to| self.unit_at(to) - self.unit_at(from);
        let shared = units(found.from.max(held.from), found.to.min(held.to));
        Some(units(found.from, found.to) - shared.saturating_sub(held.added?))
    }

    fn trust_unrepeated(
        &self,
        anchors: &mut [ResolvedCommentAnchor],
        passages: &[(usize, Range<usize>)],
    ) {
        const STEP: usize = ANCHOR_CONTEXT_LENGTH / 2;
        let text = self.text.as_bytes();
        let mut sites: HashMap<&[u8], Vec<(usize, usize)>> = HashMap::new();
        for (index, (_, passage)) in passages.iter().enumerate() {
            if passage.len() >= 2 * STEP {
                for offset in 0..STEP {
                    let site = passage.start + offset;
                    let words = &text[site..site + STEP];
                    sites.entry(words).or_default().push((index, offset));
                }
            }
        }
        let mut repeated = vec![false; passages.len()];
        for (step, words) in text.as_chunks::<STEP>().0.iter().enumerate() {
            let Some(sites) = sites.get_mut(words.as_slice()) else {
                continue;
            };
            sites.retain(|&(index, offset)| {
                let passage = &passages[index].1;
                repeated[index] |= (step * STEP).checked_sub(offset).is_some_and(|start| {
                    start != passage.start && text[start..].starts_with(&text[passage.clone()])
                });
                !repeated[index]
            });
        }
        for ((anchor, _), repeated) in passages.iter().zip(repeated) {
            if !repeated {
                anchors[*anchor].added = Some(0);
            }
        }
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
    placed: &[ResolvedCommentAnchor],
) -> Vec<ResolvedCommentAnchor> {
    let projection = DocumentTextProjection::build(document);
    let placed: HashMap<_, _> = placed
        .iter()
        .map(|anchor| (&anchor.comment_id, anchor))
        .collect();
    let mut resolved = Vec::new();
    let mut passages = Vec::new();
    for (comment_id, anchor, snapshot_revision) in items {
        let quote = anchor.quote_exact.as_str();
        let kept = placed
            .get(&comment_id)
            .copied()
            .filter(|placed| projection.keeps_words(quote, placed));
        let intact = kept.is_some_and(|kept| {
            let [from, to] =
                [kept.from, kept.to].map(|position| projection.byte_index_at(position));
            &projection.text[from..to] == quote
        });
        let found = (!intact)
            .then(|| {
                resolve_comment_anchor_in_projection(
                    document,
                    &projection,
                    anchor,
                    current_revision,
                    snapshot_revision,
                )
            })
            .flatten()
            .filter(|found| kept.is_none_or(|kept| found.from < kept.to && found.to > kept.from));
        if let Some(found) = found {
            if let Some(passage) = projection.original_passage(anchor, found.from) {
                passages.push((resolved.len(), passage));
            }
            resolved.push(ResolvedCommentAnchor {
                comment_id,
                from: found.from,
                to: found.to,
                added: kept.and_then(|kept| projection.added_after_match(kept, &found)),
            });
        } else {
            resolved.extend(kept.cloned());
        }
    }
    projection.trust_unrepeated(&mut resolved, &passages);
    resolved.sort_by_key(|anchor| (anchor.from, anchor.to));
    resolved
}

type CommentOrder = Arc<HashMap<Arc<str>, usize>>;

struct RememberedVersion {
    root: Weak<Node>,
    comments: CommentOrder,
    anchors: Vec<ResolvedCommentAnchor>,
    split: Vec<SplitQuote>,
}

#[derive(Clone)]
struct SplitQuote {
    comment_id: Arc<str>,
    rows: Arc<[NodeRef]>,
    from: usize,
    to: usize,
    added: Option<usize>,
}

impl SplitQuote {
    fn of(anchor: &ResolvedCommentAnchor, rows: &[(usize, NodeRef)]) -> Option<Self> {
        let first = rows.partition_point(|(start, _)| *start <= anchor.from);
        let last = rows.partition_point(|(start, _)| *start < anchor.to);
        let rows = rows.get(first.checked_sub(1)?..last)?;
        Some(Self {
            comment_id: anchor.comment_id.clone(),
            from: anchor.from - rows.first()?.0,
            to: anchor.to - rows.last()?.0,
            added: anchor.added,
            rows: rows.iter().map(|(_, node)| node.clone()).collect(),
        })
    }
}

pub struct RecalledAnchors {
    pub anchors: Vec<ResolvedCommentAnchor>,
    pub moving: Vec<ResolvedCommentAnchor>,
    pub has_new_comments: bool,
    known: CommentOrder,
}

impl RecalledAnchors {
    pub fn add_moved(&mut self, moved: Vec<ResolvedCommentAnchor>, old: &NodeRef, new: &NodeRef) {
        let [before, after] =
            [old, new].map(|root| LazyCell::new(|| DocumentTextProjection::of(&root.children)));
        let words = |text: &DocumentTextProjection, anchor: &ResolvedCommentAnchor| {
            text.text[text.byte_index_at(anchor.from)..text.byte_index_at(anchor.to)].to_owned()
        };
        let held: HashMap<_, _> = self
            .moving
            .iter()
            .map(|anchor| (&anchor.comment_id, anchor))
            .collect();
        self.anchors.extend(moved.into_iter().filter(|anchor| {
            !self.known.contains_key(&anchor.comment_id)
                || held
                    .get(&anchor.comment_id)
                    .is_some_and(|held| words(&before, held) == words(&after, anchor))
        }));
    }
}

#[derive(Default)]
pub struct CommentAnchorHistory {
    comments: CommentOrder,
    versions: Vec<RememberedVersion>,
    split: Vec<SplitQuote>,
}

impl CommentAnchorHistory {
    pub fn set_comments(&mut self, ids: impl Iterator<Item = Arc<str>>) {
        let comments = ids.enumerate().map(|(order, id)| (id, order)).collect();
        if *self.comments != comments {
            self.comments = Arc::new(comments);
        }
        let comments = &self.comments;
        self.split
            .retain(|quote| comments.contains_key(&quote.comment_id));
    }

    pub fn split_comments(&self) -> HashSet<Arc<str>> {
        let ids = self.split.iter().map(|quote| quote.comment_id.clone());
        ids.collect()
    }

    pub fn forget_split_comments(&mut self) {
        self.split.clear();
    }

    pub fn follow_split_comments(
        &mut self,
        old: &NodeRef,
        new: &NodeRef,
        held: &[ResolvedCommentAnchor],
        anchors: &mut Vec<ResolvedCommentAnchor>,
        recalled: bool,
    ) -> bool {
        if recalled && let Some(index) = self.position(&Arc::downgrade(new)) {
            let version = &self.versions[index];
            self.split
                .retain(|quote| !version.comments.contains_key(&quote.comment_id));
            let known = version.split.iter();
            self.split.extend(
                known
                    .filter(|quote| self.comments.contains_key(&quote.comment_id))
                    .cloned(),
            );
        }
        let shown = comment_ids(anchors);
        self.split
            .retain(|quote| !shown.contains(&quote.comment_id));
        let split = self.split_comments();
        let mut lost = held
            .iter()
            .filter(|anchor| {
                !shown.contains(&anchor.comment_id) && !split.contains(&anchor.comment_id)
            })
            .peekable();
        if split.is_empty() && lost.peek().is_none() {
            return false;
        }
        let rows = textblocks(&new.children);
        let places = rows.iter().enumerate();
        let places: HashMap<_, _> = places.map(|(row, (_, node))| (node.id, row)).collect();
        let place = |node: &NodeRef| {
            let row = *places.get(&node.id)?;
            Arc::ptr_eq(&rows[row].1, node).then_some(row)
        };
        let whole = |quote: &SplitQuote| {
            let first = place(&quote.rows[0])?;
            let mut following = quote.rows.iter().enumerate();
            following
                .all(|(offset, node)| place(node) == Some(first + offset))
                .then(|| {
                    let last = first + quote.rows.len() - 1;
                    (rows[first].0 + quote.from, rows[last].0 + quote.to)
                })
        };
        self.split.retain(|quote| {
            let Some((from, to)) = whole(quote) else {
                return true;
            };
            anchors.push(ResolvedCommentAnchor {
                comment_id: quote.comment_id.clone(),
                from,
                to,
                added: quote.added,
            });
            false
        });
        if lost.peek().is_some() {
            let old_rows = textblocks(&old.children);
            self.split.extend(lost.filter_map(|anchor| {
                let quote = SplitQuote::of(anchor, &old_rows)?;
                let moved = quote.rows.iter().all(|node| place(node).is_some());
                (moved && whole(&quote).is_none()).then_some(quote)
            }));
        }
        self.split_comments() != split
    }

    pub fn remember(&mut self, root: &NodeRef, anchors: &[ResolvedCommentAnchor]) {
        let root = Arc::downgrade(root);
        let mut anchors = anchors.to_vec();
        self.versions
            .retain(|version| version.root.strong_count() > 0);
        if let Some(index) = self.position(&root) {
            let shown = comment_ids(&anchors);
            let hidden = self.versions.remove(index).anchors.into_iter();
            anchors.extend(hidden.filter(|anchor| !shown.contains(&anchor.comment_id)));
        } else if self.versions.len() == REMEMBERED_VERSIONS {
            self.versions.remove(0);
        }
        self.versions.push(RememberedVersion {
            root,
            comments: self.comments.clone(),
            anchors,
            split: self.split.clone(),
        });
    }

    pub fn recall(
        &self,
        root: &NodeRef,
        held: &[ResolvedCommentAnchor],
    ) -> Option<RecalledAnchors> {
        let version = &self.versions[self.position(&Arc::downgrade(root))?];
        let anchors: Vec<_> = version
            .anchors
            .iter()
            .filter(|anchor| self.comments.contains_key(&anchor.comment_id))
            .cloned()
            .collect();
        let recalled = comment_ids(&anchors);
        let moving = held
            .iter()
            .filter(|anchor| !recalled.contains(&anchor.comment_id))
            .cloned()
            .collect();
        let has_new_comments = !Arc::ptr_eq(&version.comments, &self.comments)
            && self
                .comments
                .keys()
                .any(|id| !version.comments.contains_key(id));
        Some(RecalledAnchors {
            anchors,
            moving,
            has_new_comments,
            known: version.comments.clone(),
        })
    }

    pub fn sort(&self, anchors: &mut [ResolvedCommentAnchor]) {
        anchors.sort_by_key(|anchor| {
            let order = self.comments.get(&anchor.comment_id);
            (anchor.from, anchor.to, order.copied())
        });
    }

    fn position(&self, root: &Weak<Node>) -> Option<usize> {
        self.versions
            .iter()
            .position(|version| version.root.ptr_eq(root))
    }
}

fn comment_ids(anchors: &[ResolvedCommentAnchor]) -> HashSet<Arc<str>> {
    anchors
        .iter()
        .map(|anchor| anchor.comment_id.clone())
        .collect()
}

pub fn remap_anchors_through_mapping(
    anchors: &[ResolvedCommentAnchor],
    new: &NodeRef,
    mapping: &Mapping,
) -> Vec<ResolvedCommentAnchor> {
    let inserted = mapping.old.start..mapping.old.start + mapping.inserted;
    let text = LazyCell::new(|| DocumentTextProjection::around(new, &inserted));
    let units_inserted_within = |range: &Range<usize>| {
        let [from, to] =
            [range.start, range.end].map(|position| position.clamp(inserted.start, inserted.end));
        if from == to {
            return 0;
        }
        let (start, text) = &*text;
        text.unit_at(to - start) - text.unit_at(from - start)
    };
    let mut remapped: Vec<_> = anchors
        .iter()
        .filter_map(|anchor| {
            let range = mapping.map_anchor(anchor.from..anchor.to)?;
            Some(ResolvedCommentAnchor {
                comment_id: anchor.comment_id.clone(),
                from: range.start,
                to: range.end,
                added: anchor
                    .added
                    .map(|added| added + units_inserted_within(&range)),
            })
        })
        .collect();
    remapped.sort_by_key(|anchor| (anchor.from, anchor.to));
    remapped
}

fn inserted_within(mapping: &Mapping, range: &Range<usize>) -> usize {
    let start = mapping.old.start;
    (start + mapping.inserted)
        .min(range.end)
        .saturating_sub(start.max(range.start))
}

pub fn remap_anchors_through_replacements(
    anchors: &[ResolvedCommentAnchor],
    document: &Document,
    mappings: &[Mapping],
    replacement: &str,
) -> Vec<ResolvedCommentAnchor> {
    let map = |(anchor, added): (Range<usize>, usize), mapping: &Mapping| {
        let old = &mapping.old;
        if anchor.start > old.end || anchor.end < old.start {
            return Some((mapping.map_anchor(anchor)?, added));
        }
        let was = text_for_range(document, old.clone()).unwrap_or_default();
        let shared_start = |end: usize| {
            shared_bytes(
                was[..was.len() - end].chars(),
                replacement[..replacement.len() - end].chars(),
            )
        };
        let shared_end = |start: usize| {
            shared_bytes(
                was[start..].chars().rev(),
                replacement[start..].chars().rev(),
            )
        };
        let (prefix, suffix) = if anchor.end <= old.end {
            let prefix = shared_start(0);
            (prefix, shared_end(prefix))
        } else {
            let suffix = shared_end(0);
            (shared_start(suffix), suffix)
        };
        let [prefix, suffix] =
            [&was[..prefix], &was[was.len() - suffix..]].map(|kept| kept.encode_utf16().count());
        let mapping = Mapping {
            old: old.start + prefix..old.end - suffix,
            inserted: mapping.inserted.saturating_sub(prefix + suffix),
        };
        let range = mapping.map_anchor(anchor)?;
        let added = added + inserted_within(&mapping, &range);
        Some((range, added))
    };
    anchors
        .iter()
        .filter_map(|anchor| {
            let placed = (anchor.from..anchor.to, 0);
            let (range, inserted) = mappings.iter().try_fold(placed, map)?;
            Some(ResolvedCommentAnchor {
                comment_id: anchor.comment_id.clone(),
                from: range.start,
                to: range.end,
                added: anchor.added.map(|added| added + inserted),
            })
        })
        .collect()
}

pub fn remap_anchors_through_change(
    anchors: &[ResolvedCommentAnchor],
    old: &NodeRef,
    new: &NodeRef,
    caret: usize,
) -> (Vec<ResolvedCommentAnchor>, Range<usize>) {
    let (old, new) = (&old.children, &new.children);
    let before = old.shared(new, false);
    let after = old.shared(new, true).min(old.len().min(new.len()) - before);
    let start = old.prefix(before);
    let old_end = old.prefix(old.len() - after);
    let new_end = new.prefix(new.len() - after);
    let changed = |blocks: &Sequence<NodeRef>| {
        let changed = blocks.split(before).1;
        let len = changed.len() - after;
        changed.split(len).0
    };
    let (old_blocks, new_blocks) = (changed(old), changed(new));
    let (old_rows, new_rows) = (textblocks(&old_blocks), textblocks(&new_blocks));
    let layout = |rows: &[(usize, NodeRef)]| -> Vec<_> {
        let rows = rows.iter();
        rows.map(|(start, node)| (*start, node.id, node.units()))
            .collect()
    };
    let same_layout = old_end == new_end && layout(&old_rows) == layout(&new_rows);
    let (followed, new_text) =
        follow_kept_rows(anchors, &old_rows, &new_rows, start..old_end, new_end);
    if !new_text && followed.iter().all(Option::is_some) {
        let followed = anchors.iter().zip(followed);
        let mut followed: Vec<_> = followed
            .filter_map(|(anchor, place)| {
                let (from, to, _) = place??;
                Some(ResolvedCommentAnchor {
                    from,
                    to,
                    ..anchor.clone()
                })
            })
            .collect();
        followed.sort_by_key(|anchor| (anchor.from, anchor.to));
        return (followed, start..start);
    }
    let [old_text, new_text] = [&old_blocks, &new_blocks].map(DocumentTextProjection::of);
    let (was, now) = (old_text.text.as_str(), new_text.text.as_str());
    let caret = new_text.byte_index_at(caret.clamp(start, new_end) - start);
    let mut suffix = shared_bytes(was.chars().rev(), now[caret..].chars().rev());
    let prefix = shared_bytes(
        was[..was.len() - suffix].chars(),
        now[..now.len() - suffix].chars(),
    );
    let after_change = shared_bytes(
        was[prefix..was.len() - suffix].chars().rev(),
        now[prefix..now.len() - suffix].chars().rev(),
    );
    suffix += after_change;
    let removed = &was[prefix..was.len() - suffix];
    let added = &now[prefix..now.len() - suffix];
    let joined = removed
        .strip_prefix(ANCHOR_BLOCK_SEPARATOR)
        .filter(|row| added.strip_suffix(ANCHOR_BLOCK_SEPARATOR) == Some(row));
    let split = removed
        .strip_suffix(ANCHOR_BLOCK_SEPARATOR)
        .filter(|row| added.strip_prefix(ANCHOR_BLOCK_SEPARATOR) == Some(row));
    let moved_a_break = joined.is_some() || split.is_some();
    let at_caret = after_change == 0 && (removed.is_empty() || added.is_empty());
    let [prefix, suffix] =
        [&was[..prefix], &was[was.len() - suffix..]].map(|shared| shared.encode_utf16().count());
    let mapping = Mapping {
        old: prefix..old_text.units() - suffix,
        inserted: new_text.units() - suffix - prefix,
    };
    let separator = ANCHOR_BLOCK_SEPARATOR.encode_utf16().count();
    let step = |at: usize, old: usize, inserted: usize| Mapping {
        old: at..at + old,
        inserted,
    };
    let steps = if let Some(row) = joined {
        let end = prefix + row.encode_utf16().count();
        vec![step(prefix, separator, 0), step(end, 0, separator)]
    } else if let Some(row) = split {
        let end = prefix + separator + row.encode_utf16().count();
        vec![step(prefix, 0, separator), step(end, separator, 0)]
    } else {
        vec![mapping.clone()]
    };
    let map = |position: usize, is_end: bool| {
        if position < start {
            return Some(position);
        }
        if position >= old_end {
            return Some(position - old_end + new_end);
        }
        let unit = steps
            .iter()
            .fold(old_text.unit_at(position - start), |unit, step| {
                step.map(unit, !is_end)
            });
        let position = if is_end {
            new_text.end_pos_at_unit(unit)
        } else {
            new_text.pos_at_unit(unit)
        };
        position.map(|position| start + position)
    };
    let [old_units, new_units] =
        [was, now].map(|text| LazyCell::new(move || text.encode_utf16().collect::<Vec<_>>()));
    let unchanged = |anchor: &ResolvedCommentAnchor| {
        same_layout && anchor.from >= start && anchor.to <= old_end && {
            let words = |text: &DocumentTextProjection| {
                text.unit_at(anchor.from - start)..text.unit_at(anchor.to - start)
            };
            old_units[words(&old_text)] == new_units[words(&new_text)]
        }
    };
    let mut remapped: Vec<_> = anchors
        .iter()
        .zip(followed)
        .filter_map(|(anchor, followed)| {
            let (from, to, kept) = match followed {
                Some(place) => place?,
                None if unchanged(anchor) => (anchor.from, anchor.to, false),
                None => (map(anchor.from, false)?, map(anchor.to, true)?, false),
            };
            let inserted = if kept || moved_a_break {
                Some(0)
            } else {
                at_caret.then(|| {
                    let [from, to] = [from, to]
                        .map(|position| new_text.unit_at(position.clamp(start, new_end) - start));
                    inserted_within(&mapping, &(from..to))
                })
            };
            (from < to).then(|| ResolvedCommentAnchor {
                comment_id: anchor.comment_id.clone(),
                from,
                to,
                added: anchor
                    .added
                    .zip(inserted)
                    .map(|(added, inserted)| added + inserted),
            })
        })
        .collect();
    remapped.sort_by_key(|anchor| (anchor.from, anchor.to));
    let inserted = prefix..prefix + mapping.inserted;
    let inserted = if inserted.is_empty() {
        start..start
    } else {
        start + new_text.pos_at_unit(inserted.start).unwrap_or(0)
            ..start + new_text.end_pos_at_unit(inserted.end).unwrap_or(0)
    };
    (remapped, inserted)
}

type FollowedAnchor = Option<Option<(usize, usize, bool)>>;

fn follow_kept_rows(
    anchors: &[ResolvedCommentAnchor],
    old_rows: &[(usize, NodeRef)],
    new_rows: &[(usize, NodeRef)],
    changed: Range<usize>,
    new_end: usize,
) -> (Vec<FollowedAnchor>, bool) {
    let places = |from: &[(usize, NodeRef)], to: &[(usize, NodeRef)]| -> Vec<_> {
        let ids = to.iter().enumerate().map(|(row, (_, node))| (node.id, row));
        let ids: HashMap<_, _> = ids.collect();
        from.iter()
            .map(|(_, node)| ids.get(&node.id).copied())
            .collect()
    };
    let (to_new, to_old) = (places(old_rows, new_rows), places(new_rows, old_rows));
    let kept =
        |row: usize| to_new[row].filter(|place| Arc::ptr_eq(&old_rows[row].1, &new_rows[*place].1));
    let follow = |rows: usize, position: usize| {
        let row = rows.checked_sub(1)?;
        let place = kept(row)?;
        let offset = position - changed.start - old_rows[row].0;
        Some((row, place, changed.start + new_rows[place].0 + offset))
    };
    let shift = |position: usize| position - changed.end + new_end;
    let within = |rows: &[Option<usize>], range: Range<usize>| {
        rows.iter().flatten().all(|row| range.contains(row))
    };
    let has_new_text = |(place, (_, node)): (usize, &(usize, NodeRef))| {
        (node.is_atom() || node.children.units() > 0)
            && to_old[place].is_none_or(|row| kept(row).is_none())
    };
    let followed = |anchor: &ResolvedCommentAnchor| {
        if anchor.to <= changed.start {
            return Some(Some((anchor.from, anchor.to, true)));
        }
        if anchor.from >= changed.end {
            return Some(Some((shift(anchor.from), shift(anchor.to), true)));
        }
        let (first, new_first, from) = if anchor.from < changed.start {
            (0, 0, anchor.from)
        } else {
            let from = anchor.from - changed.start;
            follow(
                old_rows.partition_point(|(start, _)| *start <= from),
                anchor.from,
            )?
        };
        let (last, new_last, to) = if anchor.to >= changed.end {
            (old_rows.len(), new_rows.len(), shift(anchor.to))
        } else {
            let to = anchor.to - changed.start;
            let (row, place, to) = follow(
                old_rows.partition_point(|(start, _)| *start < to),
                anchor.to,
            )?;
            (row + 1, place + 1, to)
        };
        let whole = from < to
            && within(&to_new[first..last], new_first..new_last)
            && within(&to_old[new_first..new_last], first..last)
            && to_new[first..last].iter().flatten().is_sorted();
        Some(whole.then(|| {
            let mut rows = new_rows.iter().enumerate().take(new_last).skip(new_first);
            (from, to, !rows.any(has_new_text))
        }))
    };
    let new_text = new_rows.iter().enumerate().any(has_new_text);
    (anchors.iter().map(followed).collect(), new_text)
}

fn textblocks(blocks: &Sequence<NodeRef>) -> Vec<(usize, NodeRef)> {
    fn visit(node: &NodeRef, start: usize, found: &mut Vec<(usize, NodeRef)>) {
        if node.is_textblock() || node.is_atom() {
            found.push((start, node.clone()));
            return;
        }
        let mut start = start + 1;
        node.children.visit(&mut |child| {
            visit(child, start, found);
            start += child.units();
        });
    }
    let mut found = Vec::new();
    let mut start = 0;
    blocks.visit(&mut |child| {
        visit(child, start, &mut found);
        start += child.units();
    });
    found
}

pub fn restore_comment_anchors<'a>(
    document: &Document,
    current_revision: Option<u64>,
    items: impl IntoIterator<Item = (Arc<str>, &'a CommentAnchor, Option<u64>)>,
    anchors: &[ResolvedCommentAnchor],
    inserted: Range<usize>,
    recalled: bool,
) -> Vec<ResolvedCommentAnchor> {
    let projection = DocumentTextProjection::build(document);
    let text = projection.text.as_str();
    let start = projection.byte_index_at(inserted.start);
    let end = projection.byte_index_at(inserted.end);
    let units = LazyCell::new(|| text.encode_utf16().collect::<Vec<_>>());
    let held: HashMap<_, _> = anchors
        .iter()
        .map(|anchor| (&anchor.comment_id, anchor))
        .collect();
    let mut restored = Vec::new();
    let mut passages = Vec::new();
    for (comment_id, anchor, snapshot_revision) in items {
        let quote = anchor.quote_exact.as_str();
        let nearby = text.floor_char_boundary(start.saturating_sub(quote.len()))
            ..text.ceil_char_boundary(end + quote.len());
        let intact = |held: &ResolvedCommentAnchor| {
            let words = projection.unit_at(held.from)..projection.unit_at(held.to);
            recalled
                || held.to < inserted.start
                || held.from > inserted.end
                || units[words].iter().copied().eq(quote.encode_utf16())
        };
        let held = held.get(&comment_id).copied();
        let found = if !text[nearby].contains(quote) || held.is_some_and(intact) {
            None
        } else {
            resolve_comment_anchor_in_projection(
                document,
                &projection,
                anchor,
                current_revision,
                snapshot_revision,
            )
            .filter(|range| {
                range.from < inserted.end
                    && range.to > inserted.start
                    && held.is_none_or(|held| range.from < held.to && range.to > held.from)
            })
        };
        if let Some(range) = found {
            if let Some(passage) = projection.original_passage(anchor, range.from) {
                passages.push((restored.len(), passage));
            }
            restored.push(ResolvedCommentAnchor {
                comment_id,
                from: range.from,
                to: range.to,
                added: held.and_then(|held| projection.added_after_match(held, &range)),
            });
        } else {
            restored.extend(held.cloned());
        }
    }
    projection.trust_unrepeated(&mut restored, &passages);
    restored.sort_by_key(|anchor| (anchor.from, anchor.to));
    restored
}

fn shared_bytes(left: impl Iterator<Item = char>, right: impl Iterator<Item = char>) -> usize {
    left.zip(right)
        .take_while(|(left, right)| left == right)
        .map(|(shared, _)| shared.len_utf8())
        .sum()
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
        assert!(capture_comment_anchor(&document, 7, 8).is_none());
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
        assert!(capture_comment_anchor(&document, 1, 4).is_none());
        assert!(capture_comment_anchor(&document, 5, 6).is_none());
        let long_start = 7;
        assert!(
            capture_comment_anchor(
                &document,
                long_start,
                long_start + MAX_ANCHOR_QUOTE_LENGTH + 1
            )
            .is_none()
        );
        assert!(
            capture_comment_anchor(&document, long_start, long_start + MAX_ANCHOR_QUOTE_LENGTH)
                .is_some()
        );
    }

    #[test]
    fn clamps_prefix_and_suffix_to_utf16_and_utf8_byte_bounds() {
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
        assert!(resolve_comment_anchor(&document, &anchor, Some(6), Some(5)).is_none());
    }

    #[test]
    fn remaps_anchors_through_editor_model_mapping() {
        let document = doc(json!([p("Hello brave new world")]));
        let mut model = EditorModel::new(document);
        let anchors = vec![ResolvedCommentAnchor {
            comment_id: "c1".into(),
            from: 7,
            to: 12,
            added: None,
        }];
        model.select(Selection::caret(1));
        model.replace(1..1, "very ").unwrap();
        let mapping = model.last_mapping.clone().unwrap();
        let shifted = remap_anchors_through_mapping(&anchors, &model.document.root, &mapping);
        assert_eq!(shifted.len(), 1);
        assert_eq!((shifted[0].from, shifted[0].to), (12, 17));

        model.replace(11..18, "").unwrap();
        let delete_mapping = model.last_mapping.clone().unwrap();
        let deleted =
            remap_anchors_through_mapping(&shifted, &model.document.root, &delete_mapping);
        assert!(deleted.is_empty());
    }

    #[test]
    fn a_save_keeps_a_place_only_while_most_of_its_words_are_the_original_ones() {
        let before = doc(json!([p("a beta one"), p("the beta two")]));
        let original = capture_comment_anchor(&before, 17, 21).unwrap();
        assert_eq!(original.quote_exact, "beta");
        let mut changed_context = original.clone();
        changed_context.quote_suffix.push('!');
        let first_copy = (3, 7);
        for (anchor, replaced, text, expected) in [
            (&original, 19..19, "x", (17, 22)),
            (&original, 20..21, "", (17, 20)),
            (&original, 18..21, "", first_copy),
            (&original, 19..19, "new words", first_copy),
            (&changed_context, 19..19, "x", first_copy),
        ] {
            let mut model = EditorModel::new(before.clone());
            let comments = || [(Arc::from("beta"), anchor, Some(1))];
            let held = resolve_comment_anchors(&before, Some(2), comments(), &[]);
            model.replace(replaced, text).unwrap();
            let mapping = model.last_mapping.as_ref().unwrap();
            let held = remap_anchors_through_mapping(&held, &model.document.root, mapping);
            let saved = resolve_comment_anchors(&model.document, Some(3), comments(), &held);
            let places: Vec<_> = saved.iter().map(|a| (a.from, a.to)).collect();
            assert_eq!(places, [expected], "{text:?}");
        }
    }

    #[test]
    fn keeps_anchors_beside_a_character_swapped_with_an_unknown_node() {
        let unknown = json!({"type": "futureAtom"});
        let before = doc(json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "beta q"},
            unknown,
            {"type": "text", "text": " beta"}
        ]}]));
        let anchors = [(1, 5), (9, 13)].map(|(from, to)| ResolvedCommentAnchor {
            comment_id: "beta".into(),
            from,
            to,
            added: None,
        });
        let mut model = EditorModel::new(before.clone());
        model.select(Selection { anchor: 6, head: 7 });
        let copied = doc(json!([{"type": "paragraph", "content": [unknown]}]));
        model.insert_slice(copied, true).unwrap();
        let after = &model.document;
        assert_eq!(after.units(), before.units());

        for (old, new) in [(&before, after), (after, &before)] {
            let (remapped, _) = remap_anchors_through_change(&anchors, &old.root, &new.root, 7);
            assert_eq!(remapped, anchors);
        }
    }

    #[test]
    fn restored_anchors_on_the_same_words_keep_comment_order() {
        let ids = ["h", "c", "f", "a", "g", "b", "e", "d"];
        let before = doc(json!([p("old beta")]));
        let beta = capture_comment_anchor(&before, 5, 9).unwrap();
        let comments = || ids.map(|id| (Arc::from(id), &beta, Some(1)));
        let held = resolve_comment_anchors(&before, Some(1), comments(), &[]);
        let after = doc(json!([p("new old beta")]));

        for held in [held, Vec::new()] {
            let (held, _) = remap_anchors_through_change(&held, &before.root, &after.root, 5);
            let restored = restore_comment_anchors(
                &after,
                Some(2),
                comments(),
                &held,
                1..after.units(),
                false,
            );
            let order: Vec<_> = restored.iter().map(|a| a.comment_id.as_ref()).collect();
            assert_eq!(order, ids);
            assert!(restored.iter().all(|a| (a.from, a.to) == (9, 13)));
        }
    }

    #[test]
    fn keeps_anchors_when_a_joined_row_leaves_an_empty_line() {
        let item = |content: Value| json!({"type": "listItem", "content": content});
        let list = |content: Value| json!({"type": "bulletList", "content": content});
        let nested = list(json!([item(json!([p("nested beta")]))]));
        let before = doc(json!([
            p("first beta"),
            list(json!([item(json!([p("row beta end"), nested]))])),
            p("last beta")
        ]));
        let words = |document: &Document| {
            let projection = DocumentTextProjection::build(document);
            projection
                .text
                .match_indices("beta")
                .map(|(byte, word)| ResolvedCommentAnchor {
                    comment_id: "beta".into(),
                    from: projection.pos_at_byte(byte).unwrap(),
                    to: projection.end_pos_at_byte(byte + word.len()).unwrap(),
                    added: None,
                })
                .collect::<Vec<_>>()
        };
        let row = words(&before)[1].from - "row ".len();
        let mut model = EditorModel::new(before.clone());
        model.select(Selection::caret(row));
        model.backspace_smart(false).unwrap();
        let after = &model.document;
        assert_eq!(
            DocumentTextProjection::build(after).text,
            "first betarow beta end\n\nnested beta\nlast beta"
        );

        let caret = model.selection.range().end;
        for (old, new, caret) in [(&before, after, caret), (after, &before, row)] {
            let (remapped, _) =
                remap_anchors_through_change(&words(old), &old.root, &new.root, caret);
            assert_eq!(remapped, words(new));
        }
    }

    #[test]
    fn text_typed_between_the_ends_of_a_highlight_counts_as_added() {
        let mut model = EditorModel::new(doc(json!([p("one"), p("two"), p("three")])));
        let old = model.document.root.clone();
        let anchor = ResolvedCommentAnchor {
            comment_id: "lines".into(),
            from: 1,
            to: 16,
            added: Some(0),
        };
        model.select(Selection::caret(8));
        model.replace(8..8, "new").unwrap();
        let (remapped, _) = remap_anchors_through_change(
            std::slice::from_ref(&anchor),
            &old,
            &model.document.root,
            11,
        );
        let expected = ResolvedCommentAnchor {
            to: 19,
            added: Some(3),
            ..anchor
        };
        assert_eq!(remapped, [expected]);
    }

    #[test]
    fn a_moved_block_keeps_its_comment_beside_repeated_words() {
        let rule = json!({"type": "horizontalRule"});
        let mut model = EditorModel::new(doc(json!([p("ab"), rule, p("cd"), p("ab"), p("cd")])));
        let anchor = |id: &str, from, to| ResolvedCommentAnchor {
            comment_id: id.into(),
            from,
            to,
            added: None,
        };
        let anchors = [
            anchor("above", 1, 5),
            anchor("split", 1, 8),
            anchor("moved", 6, 8),
            anchor("passed", 10, 12),
        ];
        let old = model.document.root.clone();
        let id = old.children.get(2).unwrap().id;
        model.move_block(5, id, 17).unwrap();
        let caret = model.selection.range().end;
        let (remapped, inserted) =
            remap_anchors_through_change(&anchors, &old, &model.document.root, caret);
        let expected = [
            anchor("above", 1, 5),
            anchor("passed", 6, 8),
            anchor("moved", 14, 16),
        ];
        assert_eq!(remapped, expected);
        assert!(inserted.is_empty());
    }
}
