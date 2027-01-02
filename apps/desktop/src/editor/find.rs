use std::{collections::HashMap, ops::Range};

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, Hsla, KeyDownEvent, MouseButton, Subscription,
    WeakEntity, Window, div, prelude::*, px, rgb, rgba, svg,
};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use super::{
    EditorPane,
    document::{Document, NodeRef, inline_text, utf8},
    model::Selection,
    transcript::TranscriptView,
};
use crate::ui::a11y::Accessible;
use crate::ui::{
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FindOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
}

fn fold(text: &str, case_sensitive: bool) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(text.len());
    let mut sources = Vec::with_capacity(text.len() + 1);
    for (byte, character) in text.char_indices() {
        let start = folded.len();
        if case_sensitive {
            folded.push(character);
        } else {
            folded.extend(character.to_lowercase());
        }
        sources.extend(std::iter::repeat_n(byte, folded.len() - start));
    }
    sources.push(text.len());
    (folded, sources)
}

fn boundary(character: Option<char>) -> bool {
    !character.is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn occurrences(folded: &str, query: &str, whole_word: bool) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = folded[from..].find(query) {
        let start = from + offset;
        let end = start + query.len();
        if !whole_word
            || (boundary(folded[..start].chars().next_back())
                && boundary(folded[end..].chars().next()))
        {
            found.push(start..end);
            from = end;
        } else {
            from = start + folded[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    found
}

pub fn text_matches(text: &str, query: &str, options: FindOptions) -> Vec<Range<usize>> {
    let query = fold(query.trim(), options.case_sensitive).0;
    if query.is_empty() {
        return Vec::new();
    }
    let (folded, sources) = fold(text, options.case_sensitive);
    occurrences(&folded, &query, options.whole_word)
        .into_iter()
        .map(|range| sources[range.start]..sources[range.end])
        .filter(|range| !range.is_empty())
        .collect()
}

pub fn document_matches(
    document: &Document,
    query: &str,
    options: FindOptions,
) -> Vec<Range<usize>> {
    fn visit(
        node: &NodeRef,
        start: usize,
        query: &str,
        options: FindOptions,
        found: &mut Vec<Range<usize>>,
    ) {
        for index in 0..node.children.len() {
            let child = node.children.get(index).expect("child");
            let child_start = start + node.children.prefix(index);
            if child.is_textblock() {
                let text = inline_text(&child.children);
                let mut units = 0;
                let mut byte = 0;
                for range in text_matches(&text, query, options) {
                    units += text[byte..range.start].encode_utf16().count();
                    let len = text[range.clone()].encode_utf16().count();
                    found.push(child_start + 1 + units..child_start + 1 + units + len);
                    units += len;
                    byte = range.end;
                }
            } else if child.known() && !child.is_atom() {
                visit(child, child_start + 1, query, options, found);
            }
        }
    }
    let mut found = Vec::new();
    visit(&document.root, 0, query, options, &mut found);
    found
}

pub fn transcript_matches(words: &[&str], query: &str, options: FindOptions) -> Vec<usize> {
    let mut text = String::new();
    let mut ends = Vec::with_capacity(words.len());
    for word in words {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);
        ends.push(text.len());
    }
    text_matches(&text, query, options)
        .into_iter()
        .filter_map(|range| {
            let word = ends.partition_point(|end| *end <= range.start);
            (word < words.len()).then_some(word)
        })
        .collect()
}

pub fn highlight_ranges(text: &str, query: &str, options: FindOptions) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = query
        .split_whitespace()
        .flat_map(|token| text_matches(text, token, options))
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

pub(super) fn textblocks(document: &Document) -> Vec<(Range<usize>, &NodeRef)> {
    fn visit<'a>(node: &'a NodeRef, start: usize, found: &mut Vec<(Range<usize>, &'a NodeRef)>) {
        for index in 0..node.children.len() {
            let child = node.children.get(index).expect("child");
            let child_start = start + node.children.prefix(index);
            if child.is_textblock() {
                let end = child_start + 1 + child.children.prefix(child.children.len());
                found.push((child_start + 1..end, child));
            } else if child.known() && !child.is_atom() {
                visit(child, child_start + 1, found);
            }
        }
    }
    let mut found = Vec::new();
    visit(&document.root, 0, &mut found);
    found
}

pub fn textblock_ranges(document: &Document) -> Vec<Range<usize>> {
    textblocks(document)
        .into_iter()
        .map(|(range, _)| range)
        .collect()
}

pub fn same_text(left: &Document, right: &Document) -> bool {
    let texts = |document| {
        textblocks(document)
            .into_iter()
            .map(|(_, block)| inline_text(&block.children))
    };
    texts(left).eq(texts(right))
}

const MAX_COMPARED_BLOCKS: usize = 40_000;

const MAX_ALIGNED_BLOCKS: usize = 4_000_000;

const MAX_COMPARED_WORDS: usize = 1_000;

fn kept_blocks<'a>(old: &'a [String], new: &'a [String]) -> Vec<(usize, usize)> {
    let mut ids = HashMap::new();
    let mut identify = |texts: &'a [String]| -> Vec<usize> {
        texts
            .iter()
            .map(|text| {
                let next = ids.len();
                *ids.entry(text.as_str()).or_insert(next)
            })
            .collect()
    };
    let (old, new) = (identify(old), identify(new));
    let (prefix, suffix) = common_ends(&old, &new);
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    let (old_changed, new_changed) = (&old[prefix..old_end], &new[prefix..new_end]);
    let between = if old_changed.len().saturating_mul(new_changed.len()) > MAX_ALIGNED_BLOCKS {
        Vec::new()
    } else {
        anlg_tiptap::merge::longest_common_subsequence(old_changed, new_changed)
    };
    (0..prefix)
        .map(|index| (index, index))
        .chain(
            between
                .into_iter()
                .map(|(old, new)| (prefix + old, prefix + new)),
        )
        .chain((0..suffix).map(|index| (old_end + index, new_end + index)))
        .collect()
}

fn common_ends<T: PartialEq>(old: &[T], new: &[T]) -> (usize, usize) {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    (prefix, suffix)
}

fn align_words(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    let align = anlg_tiptap::merge::longest_common_subsequence::<&str>;
    let words = |text: &[&str]| -> Vec<usize> {
        (0..text.len())
            .filter(|index| !text[*index].trim().is_empty())
            .collect()
    };
    let (old_at, new_at) = (words(old), words(new));
    let old_words: Vec<&str> = old_at.iter().map(|index| old[*index]).collect();
    let new_words: Vec<&str> = new_at.iter().map(|index| new[*index]).collect();
    let words = align(&old_words, &new_words);
    if words.is_empty() {
        return align(old, new);
    }
    let mut kept: Vec<(usize, usize)> = Vec::new();
    for (old_word, new_word) in words {
        let (old_word, new_word) = (old_at[old_word], new_at[new_word]);
        let before = old_word.checked_sub(1).zip(new_word.checked_sub(1));
        for (old_at, new_at) in before
            .into_iter()
            .chain([(old_word, new_word), (old_word + 1, new_word + 1)])
        {
            let same = old.get(old_at).is_some_and(|word| {
                new.get(new_at) == Some(word) && (old_at == old_word || word.trim().is_empty())
            });
            if same
                && kept
                    .last()
                    .is_none_or(|(old, new)| *old < old_at && *new < new_at)
            {
                kept.push((old_at, new_at));
            }
        }
    }
    kept
}

fn text_changes(old: &str, new: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let splits = |text: &str, at: usize| {
        text.is_char_boundary(at)
            && GraphemeCursor::new(at, text.len(), true)
                .is_boundary(text, 0)
                .unwrap_or(false)
    };
    let units = |text: &str| text.encode_utf16().count();
    let (prefix, suffix) = common_ends(old.as_bytes(), new.as_bytes());
    let prefix = (0..=prefix)
        .rev()
        .find(|at| splits(old, *at) && splits(new, *at))
        .unwrap_or(0);
    let suffix = (0..=suffix)
        .rev()
        .find(|at| splits(old, old.len() - at) && splits(new, new.len() - at))
        .unwrap_or(0);
    let cut_word = |text: &str| {
        let (before, after) = text[prefix..].split_at(text.len() - suffix - prefix);
        let head = before.split_word_bounds().next_back().map_or(0, str::len);
        let tail = after.split_word_bounds().next().map_or(0, str::len);
        (continues_word(before, after) && head < before.len()).then_some(tail)
    };
    let suffix = suffix
        - cut_word(old)
            .filter(|_| cut_word(new).is_some())
            .unwrap_or(0);
    let start = units(&old[..prefix]);
    let (old, new) = (
        &old[prefix..old.len() - suffix],
        &new[prefix..new.len() - suffix],
    );
    let words = |text| -> Vec<&str> {
        UnicodeSegmentation::split_word_bounds(text)
            .take(MAX_COMPARED_WORDS + 1)
            .collect()
    };
    let (old_words, new_words) = (words(old), words(new));
    let kept = if old_words.len().max(new_words.len()) > MAX_COMPARED_WORDS {
        Vec::new()
    } else {
        align_words(&old_words, &new_words)
    };
    let starts = |words: &[&str]| -> Vec<usize> {
        words
            .iter()
            .scan(start, |at, word| {
                *at += units(word);
                Some(*at - units(word))
            })
            .collect()
    };
    let (old_starts, new_starts) = (starts(&old_words), starts(&new_words));
    let (mut old_at, mut new_at) = (start, start);
    let mut changes = Vec::with_capacity(kept.len() + 1);
    for (old_word, new_word) in kept {
        let (old_start, new_start) = (old_starts[old_word], new_starts[new_word]);
        changes.push((old_at..old_start, new_at..new_start));
        let kept = units(old_words[old_word]);
        (old_at, new_at) = (old_start + kept, new_start + kept);
    }
    changes.push((old_at..start + units(old), new_at..start + units(new)));
    changes
}

fn carry_offset(old: &str, new: &str, offset: usize, after: Option<bool>) -> usize {
    let (mut old_at, mut new_at) = (0, 0);
    for (old, new) in text_changes(old, new) {
        if offset < old.start {
            break;
        }
        if offset <= old.end {
            return if after.unwrap_or(offset > old.start) {
                new.end
            } else {
                new.start
            };
        }
        (old_at, new_at) = (old.end, new.end);
    }
    new_at + offset - old_at
}

fn has_word(text: &str) -> bool {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .nth(1)
        .is_some()
}

fn shared_ends(old: &str, new: &str) -> (usize, usize) {
    let (prefix, suffix) = common_ends(old.as_bytes(), new.as_bytes());
    let prefix = old.floor_char_boundary(prefix);
    let suffix = old.len() - old.ceil_char_boundary(old.len() - suffix);
    (
        if has_word(&old[..prefix]) { prefix } else { 0 },
        if has_word(&old[old.len() - suffix..]) {
            suffix
        } else {
            0
        },
    )
}

fn continues_word(before: &str, after: &str) -> bool {
    let (Some(before), Some(after)) = (before.chars().next_back(), after.chars().next()) else {
        return false;
    };
    let joined = String::from_iter([before, after]);
    joined.split_word_bounds().nth(1).is_none()
}

fn split_pieces(old: &str, lines: &[String]) -> Vec<[Range<usize>; 2]> {
    let mut pieces = vec![[0..0, 0..0]; lines.len()];
    let end = old.trim_end().len();
    let mut rest = old.trim();
    for (line, [piece, _]) in lines.iter().zip(&mut pieces) {
        let line = line.trim();
        let (shared, _) = common_ends(rest.as_bytes(), line.as_bytes());
        let (kept, after) = rest.split_at(rest.floor_char_boundary(shared));
        if has_word(kept) || kept == line && !line.is_empty() && !continues_word(kept, after) {
            let start = end - rest.len();
            *piece = start..start + kept.len();
            rest = after.trim_start();
        }
    }
    let mut rest = &old[..end];
    for (line, [_, piece]) in lines.iter().zip(&mut pieces).rev() {
        let line = line.trim();
        let shared = rest
            .bytes()
            .rev()
            .zip(line.bytes().rev())
            .take_while(|(old, new)| old == new)
            .count();
        let (before, kept) = rest.split_at(rest.ceil_char_boundary(rest.len() - shared));
        if has_word(kept) || kept == line && !line.is_empty() && !continues_word(before, kept) {
            *piece = before.len()..rest.len();
            rest = before.trim_end();
        }
    }
    pieces
}

fn surviving_words(old: &str, new: &[String], blocks: Range<usize>) -> HashMap<usize, usize> {
    let words = |text| UnicodeSegmentation::unicode_words(text);
    let old: Vec<&str> = words(old).take(MAX_COMPARED_WORDS + 1).collect();
    let new: Vec<(&str, usize)> = blocks
        .flat_map(|block| words(new[block].as_str()).map(move |word| (word, block)))
        .take(MAX_COMPARED_WORDS + 1)
        .collect();
    let mut survived = HashMap::new();
    if old.len().max(new.len()) > MAX_COMPARED_WORDS {
        return survived;
    }
    let mut uses = HashMap::new();
    for word in &old {
        uses.entry(*word).or_insert((0, 0)).0 += 1;
    }
    for (word, _) in &new {
        if let Some(uses) = uses.get_mut(word) {
            uses.1 += 1;
        }
    }
    for (word, block) in new {
        if uses.get(word) == Some(&(1, 1)) {
            *survived.entry(block).or_default() += word.len();
        }
    }
    survived
}

fn slice<'a>(text: &'a str, range: &Range<usize>) -> Option<&'a str> {
    let (start, end) = (utf8(text, range.start).ok()?, utf8(text, range.end).ok()?);
    Some(text[start..end].trim())
}

fn letters(text: &str) -> usize {
    text.graphemes(true)
        .filter(|part| part.contains(char::is_alphanumeric))
        .count()
}

fn kept_letters(old: &str, new: &str, selected: Range<usize>) -> Option<usize> {
    let units = |text: &str| text.encode_utf16().count();
    let length = units(old);
    let mut start = 0;
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (old, new) in text_changes(old, new) {
        if !old.is_empty() || !new.is_empty() {
            runs.push(start..old.start);
            start = old.end;
        }
    }
    runs.push(start..length);
    let from = utf8(old, selected.start).ok()?;
    let mut rest = &old[from..];
    let (mut at, mut kept, mut longest) = (selected.start, 0, 0);
    let (mut starts, mut ends, mut context) = (false, false, false);
    for run in &runs {
        let (start, end) = (run.start.max(selected.start), run.end.min(selected.end));
        if start >= end {
            continue;
        }
        rest = &rest[utf8(rest, start - at).ok()?..];
        let (text, after) = rest.split_at(utf8(rest, end - start).ok()?);
        (rest, at) = (after, end);
        let count = letters(text);
        longest = longest.max(count);
        if count > 1 {
            kept += count;
        }
        let first = start == selected.start && run.start < start;
        let last = end == selected.end && run.end > end;
        if (first || last) && count > 1 {
            return None;
        }
        starts |= first || start == 0;
        ends |= last || end == length;
        context |= first || last;
    }
    if starts && ends && context {
        return None;
    }
    Some(kept.max(longest))
}

fn grapheme_edge(text: &str, offset: usize, forward: bool) -> usize {
    let Ok(at) = utf8(text, offset) else {
        return offset;
    };
    let mut cursor = GraphemeCursor::new(at, text.len(), true);
    let edge = match cursor.is_boundary(text, 0) {
        Ok(false) if forward => cursor.next_boundary(text, 0),
        Ok(false) => cursor.prev_boundary(text, 0),
        _ => return offset,
    };
    edge.ok()
        .flatten()
        .map_or(offset, |edge| text[..edge].encode_utf16().count())
}

fn shown_texts(document: &Document) -> (Vec<Range<usize>>, Vec<String>, Vec<Range<usize>>) {
    let (mut ranges, mut lines, mut embedded) = (Vec::new(), Vec::new(), Vec::new());
    let mut hidden = 0;
    for (range, block) in textblocks(document) {
        let shown = range.start - hidden;
        for index in 0..block.children.len() {
            let start = range.start + block.children.prefix(index);
            let end = range.start + block.children.prefix(index + 1);
            let node = block.children.get(index).expect("child");
            if node.text.is_none() && end > start + 1 {
                hidden += end - start - 1;
                embedded.push(start..end);
            }
        }
        ranges.push(shown..range.end - hidden);
        lines.push(inline_text(&block.children));
    }
    (ranges, lines, embedded)
}

fn without_embedded(embedded: &[Range<usize>], position: usize) -> usize {
    let hidden = embedded
        .iter()
        .map(|range| position.min(range.end).saturating_sub(range.start + 1));
    position - hidden.sum::<usize>()
}

fn with_embedded(embedded: &[Range<usize>], position: usize) -> usize {
    embedded.iter().fold(position, |position, range| {
        if position > range.start {
            position + range.len() - 1
        } else {
            position
        }
    })
}

pub fn carry_selection(
    before: &Document,
    after: &Document,
) -> impl Fn(Selection) -> Option<Selection> + Send + use<> {
    let (old_ranges, old, old_embedded) = shown_texts(before);
    let (new_ranges, new, new_embedded) = shown_texts(after);
    let kept_lines = kept_blocks(&old, &new);
    let line_at = |ranges: &[Range<usize>], position: usize| {
        ranges.partition_point(|range| range.end < position)
    };
    move |selection| {
        let shown = |position| without_embedded(&old_embedded, position);
        let real = |selection: Selection| Selection {
            anchor: with_embedded(&new_embedded, selection.anchor),
            head: with_embedded(&new_embedded, selection.head),
        };
        let selection = Selection {
            anchor: shown(selection.anchor),
            head: shown(selection.head),
        };
        let place = |position: usize, after: Option<bool>| {
            let index = line_at(&old_ranges, position);
            let offset = position.checked_sub(old_ranges.get(index)?.start)?;
            let (candidates, old_start) =
                match kept_lines.binary_search_by_key(&index, |(old, _)| *old) {
                    Ok(at) => (kept_lines[at].1..kept_lines[at].1 + 1, index),
                    Err(at) => {
                        let (old_start, start) = at
                            .checked_sub(1)
                            .map_or((0, 0), |at| (kept_lines[at].0 + 1, kept_lines[at].1 + 1));
                        let end = kept_lines.get(at).map_or(new.len(), |(_, new)| *new);
                        (start..end, old_start)
                    }
                };
            let removed_at = candidates.start;
            let expected = removed_at + index - old_start;
            let text = &old[index];
            let survived = if candidates.len() > 1 {
                surviving_words(text, &new, candidates.clone())
            } else {
                HashMap::new()
            };
            let at = utf8(text, offset).ok()?;
            let pieces = if candidates.len() > 1 {
                split_pieces(text, &new[candidates.clone()])
            } else {
                Vec::new()
            };
            let copied = |kept: &Range<usize>, block: usize| {
                let kept = &text[kept.start..kept.end];
                text.matches(kept).nth(1).is_none()
                    && candidates
                        .clone()
                        .any(|other| other != block && new[other].contains(kept))
            };
            let closest = candidates
                .clone()
                .filter_map(|block| {
                    let (prefix, suffix) = shared_ends(text, &new[block]);
                    let shared = (prefix + suffix).max(survived.get(&block).copied().unwrap_or(0));
                    let both = prefix > 0 && suffix > 0;
                    let mut beside = (both, both);
                    let found = pieces.get(block - removed_at).into_iter().flatten();
                    for kept in found
                        .filter(|kept| kept.start <= at && at <= kept.end && !copied(kept, block))
                    {
                        beside.0 |= kept.start < at && at <= kept.end;
                        beside.1 |= kept.start <= at && at < kept.end;
                    }
                    (shared > 0 || beside.0 || beside.1).then(|| {
                        let first = if after == Some(true) {
                            beside.1
                        } else {
                            beside.0
                        };
                        let changed = (text.len() - shared, new[block].len() - shared);
                        let far = block.abs_diff(expected);
                        (!(beside.0 || beside.1), !first, changed, far, block)
                    })
                })
                .min()
                .map(|(.., block)| block)
                .or_else(|| {
                    let last = candidates.clone().next_back()?;
                    let middle = (old_ranges[index].start + old_ranges[index].end) / 2;
                    let place = new_ranges[removed_at].start + middle - old_ranges[old_start].start;
                    let lines = &new_ranges[candidates.clone()];
                    Some(last.min(removed_at + lines.partition_point(|range| range.end < place)))
                });
            match closest {
                Some(block) => {
                    let offset = carry_offset(text, &new[block], offset, after);
                    let edge = grapheme_edge(&new[block], offset, after != Some(false));
                    Some((new_ranges[block].start + edge, Some(block)))
                }
                None => {
                    let next = new_ranges.get(removed_at).map(|range| range.start);
                    let previous = new_ranges[..removed_at].last().map(|range| range.end);
                    let place = if after == Some(true) {
                        next.or(previous)
                    } else {
                        previous.or(next)
                    };
                    place.map(|place| (place, None))
                }
            }
        };
        let selection_survives = |before: &Range<usize>, after: [(usize, Option<usize>); 2]| {
            let (first, last) = (
                line_at(&old_ranges, before.start),
                line_at(&old_ranges, before.end),
            );
            let chosen = |ranges: &[Range<usize>], lines: &[String], part: &Range<usize>| {
                ranges
                    .iter()
                    .zip(lines)
                    .filter_map(|(range, line)| {
                        let at = |position: usize| {
                            utf8(line, position.clamp(range.start, range.end) - range.start).ok()
                        };
                        Some(letters(&line[at(part.start)?..at(part.end)?]))
                    })
                    .sum::<usize>()
            };
            let mut lines = vec![first, last];
            lines.dedup();
            lines.into_iter().all(|index| {
                let range = &old_ranges[index];
                let part = before.start.max(range.start)..before.end.min(range.end);
                let selected = chosen(&old_ranges[index..=index], &old[index..=index], &part);
                if selected == 0
                    || kept_lines
                        .binary_search_by_key(&index, |(old, _)| *old)
                        .is_ok()
                {
                    return true;
                }
                let start = if index == first {
                    Some(after[0])
                } else {
                    place(part.start, Some(true))
                };
                let end = if index == last {
                    Some(after[1])
                } else {
                    place(part.end, Some(false))
                };
                let (Some((start, Some(from))), Some((end, Some(to)))) = (start, end) else {
                    return true;
                };
                if start > end
                    || from != to
                        && chosen(&new_ranges[from..=to], &new[from..=to], &(start..end)) > selected
                {
                    return false;
                }
                let part = part.start - range.start..part.end - range.start;
                let offset = new_ranges[from].start;
                if from == to
                    && let Some(was) = slice(&old[index], &part)
                    && let Some(now) = slice(&new[from], &(start - offset..end - offset))
                    && was != now
                    && let Some(old_left) = slice(&old[index], &(0..part.start))
                    && let Some(old_right) =
                        slice(&old[index], &(part.end..range.end - range.start))
                    && let Some(left) = slice(&new[from], &(0..start - offset))
                    && let Some(right) =
                        slice(&new[from], &(end - offset..new_ranges[from].end - offset))
                    && (index == last && now.starts_with(was)
                        || index == first && now.ends_with(was)
                        || old[index].matches(was).nth(1).is_none()
                            && (left.contains(was)
                                && (old_left.is_empty() || !left.ends_with(old_left))
                                || right.contains(was)
                                    && (old_right.is_empty() || !right.starts_with(old_right))))
                {
                    return false;
                }
                let mut blocks = vec![from, to];
                blocks.dedup();
                let mut kept = 0;
                for block in blocks {
                    match kept_letters(&old[index], &new[block], part.clone()) {
                        Some(letters) => kept += letters,
                        None => return true,
                    }
                }
                kept * 2 > selected || kept > 1 && kept * 2 == selected
            })
        };
        let range = selection.range();
        if !range.is_empty() {
            let ends = [
                place(range.start, Some(true))?,
                place(range.end, Some(false))?,
            ];
            let [(start, _), (end, _)] = ends;
            if start < end && selection_survives(&range, ends) {
                return Some(real(if selection.anchor < selection.head {
                    Selection {
                        anchor: start,
                        head: end,
                    }
                } else {
                    Selection {
                        anchor: end,
                        head: start,
                    }
                }));
            }
        }
        place(selection.head, None).map(|(head, _)| real(Selection::caret(head)))
    }
}

fn block_keys(document: &Document) -> Vec<serde_json::Value> {
    fn visit(node: &NodeRef, path: &mut Vec<serde_json::Value>, keys: &mut Vec<serde_json::Value>) {
        for index in 0..node.children.len() {
            let child = node.children.get(index).expect("child");
            if child.is_textblock() {
                keys.push(serde_json::json!({"in": path, "block": child.value()}));
            } else if child.known() && !child.is_atom() {
                path.push(serde_json::Value::Object((*child.fields).clone()));
                visit(child, path, keys);
                path.pop();
            }
        }
    }
    let mut keys = Vec::new();
    visit(&document.root, &mut Vec::new(), &mut keys);
    keys
}

pub fn block_changes(before: &Document, after: &Document) -> (Vec<usize>, Vec<usize>) {
    let (old, new) = (block_keys(before), block_keys(after));
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let old = &old[prefix..old.len() - suffix];
    let new = &new[prefix..new.len() - suffix];
    let (rows, columns) = (old.len(), new.len());
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    if rows.saturating_mul(columns) > MAX_COMPARED_BLOCKS {
        changed.extend(prefix..prefix + columns);
    } else {
        let mut common = vec![vec![0u32; columns + 1]; rows + 1];
        for row in (0..rows).rev() {
            for column in (0..columns).rev() {
                common[row][column] = if old[row] == new[column] {
                    common[row + 1][column + 1] + 1
                } else {
                    common[row + 1][column].max(common[row][column + 1])
                };
            }
        }
        let (mut row, mut column) = (0, 0);
        while row < rows || column < columns {
            if row < rows && column < columns && old[row] == new[column] {
                row += 1;
                column += 1;
            } else if row < rows
                && (column == columns || common[row + 1][column] >= common[row][column + 1])
            {
                if removed.last() != Some(&(prefix + column)) {
                    removed.push(prefix + column);
                }
                row += 1;
            } else {
                changed.push(prefix + column);
                column += 1;
            }
        }
    }
    removed.retain(|at| !changed.contains(at) && (*at == 0 || !changed.contains(&(at - 1))));
    (changed, removed)
}

pub fn editor_match_color(dark: bool) -> Hsla {
    if dark {
        rgba(0x713f1273).into()
    } else {
        rgb(0xfef08a).into()
    }
}

pub fn transcript_match_color(active: bool) -> Hsla {
    if active {
        rgb(0xeab308).into()
    } else {
        rgba(0xfef08a80).into()
    }
}

#[derive(Clone)]
pub enum FindTarget {
    Editor(WeakEntity<EditorPane>),
    Transcript(WeakEntity<TranscriptView>),
}

impl FindTarget {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Editor(a), Self::Editor(b)) => a.entity_id() == b.entity_id(),
            (Self::Transcript(a), Self::Transcript(b)) => a.entity_id() == b.entity_id(),
            _ => false,
        }
    }

    fn search(&self, query: &str, options: FindOptions, cx: &mut App) {
        match self {
            Self::Editor(editor) => {
                let _ = editor.update(cx, |editor, cx| editor.find(query, options, cx));
            }
            Self::Transcript(transcript) => {
                let _ = transcript.update(cx, |view, cx| view.find(query, options, cx));
            }
        }
    }

    fn status(&self, cx: &mut App) -> (usize, usize) {
        match self {
            Self::Editor(editor) => editor
                .update(cx, |editor, _| editor.find_status())
                .unwrap_or_default(),
            Self::Transcript(transcript) => transcript
                .upgrade()
                .map(|view| view.read(cx).find_status(cx))
                .unwrap_or_default(),
        }
    }

    fn step(&self, forward: bool, cx: &mut App) {
        match self {
            Self::Editor(editor) => {
                let _ = editor.update(cx, |editor, cx| editor.find_step(forward, cx));
            }
            Self::Transcript(transcript) => {
                let _ = transcript.update(cx, |view, cx| view.find_step(forward, cx));
            }
        }
    }

    pub(crate) fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            Self::Editor(editor) => editor.upgrade().map(|editor| editor.focus_handle(cx)),
            Self::Transcript(transcript) => transcript.upgrade().map(|view| view.focus_handle(cx)),
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(handle) = self.focus_handle(cx) {
            handle.focus(window, cx);
        }
    }
}

pub struct FindBar {
    query: Entity<TextInput>,
    replacement: Entity<TextInput>,
    options: FindOptions,
    visible: bool,
    show_replace: bool,
    allow_replace: bool,
    target: Option<FindTarget>,
    focus: FocusHandle,
    _target_changes: Option<Subscription>,
    _subscriptions: [Subscription; 2],
}

impl FindBar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Search...", cx), cx)
                .inline()
                .text_size(px(12.))
                .label("Find")
        });
        let replacement = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Replace with...", cx), cx)
                .inline()
                .text_size(px(12.))
                .label(crate::i18n::t("Replace", cx))
        });
        let subscription = cx.subscribe(&query, |this, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                this.search(cx);
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let query_placeholder = crate::i18n::t("Search...", cx);
            this.query.update(cx, |input, cx| {
                input.set_placeholder(query_placeholder);
                cx.notify();
            });
            let replace_placeholder = crate::i18n::t("Replace with...", cx);
            this.replacement.update(cx, |input, cx| {
                input.set_placeholder(replace_placeholder);
                cx.notify();
            });
            cx.notify();
        });
        Self {
            query,
            replacement,
            options: FindOptions::default(),
            visible: false,
            show_replace: false,
            allow_replace: false,
            target: None,
            focus: cx.focus_handle(),
            _target_changes: None,
            _subscriptions: [subscription, locale_subscription],
        }
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn set_target(
        &mut self,
        target: Option<FindTarget>,
        allow_replace: bool,
        cx: &mut Context<Self>,
    ) {
        self.allow_replace = allow_replace;
        if match (&self.target, &target) {
            (Some(current), Some(next)) => current.same(next),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        if let Some(previous) = self.target.take() {
            previous.search("", self.options, cx);
        }
        self._target_changes = match &target {
            Some(FindTarget::Editor(editor)) => editor
                .upgrade()
                .map(|editor| cx.observe(&editor, |_, _, cx| cx.notify())),
            Some(FindTarget::Transcript(view)) => view
                .upgrade()
                .map(|view| cx.observe(&view, |_, _, cx| cx.notify())),
            None => None,
        };
        self.target = target;
        if self.visible {
            self.search(cx);
        }
    }

    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible {
            self.dismiss(window, cx);
        } else {
            self.visible = true;
            self.query.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    pub fn toggle_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = true;
        self.show_replace = !self.show_replace;
        let input = if self.show_replace && self.allow_replace {
            &self.replacement
        } else {
            &self.query
        };
        input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.show_replace = false;
        self.options = FindOptions::default();
        self.query
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.replacement
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if let Some(target) = &self.target {
            target.search("", self.options, cx);
        }
        cx.notify();
    }

    pub fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
        if let Some(target) = &self.target {
            target.focus(window, cx);
        }
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let query = self.query.read(cx).buffer.text.clone();
        if let Some(target) = &self.target {
            target.search(&query, self.options, cx);
        }
        cx.notify();
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(target) = &self.target {
            target.step(forward, cx);
        }
        cx.notify();
    }

    fn replace(&mut self, all: bool, cx: &mut Context<Self>) {
        let Some(FindTarget::Editor(editor)) = &self.target else {
            return;
        };
        let replacement = self.replacement.read(cx).buffer.text.clone();
        let _ = editor.update(cx, |editor, cx| editor.replace_found(&replacement, all, cx));
        cx.notify();
    }

    fn toggle_option(&mut self, whole_word: bool, cx: &mut Context<Self>) {
        if whole_word {
            self.options.whole_word = !self.options.whole_word;
        } else {
            self.options.case_sensitive = !self.options.case_sensitive;
        }
        self.search(cx);
    }

    fn button(
        id: &'static str,
        icon: &'static str,
        active: bool,
        disabled: bool,
        colors: Theme,
        cx: &App,
    ) -> gpui::Stateful<gpui::Div> {
        let color = if disabled {
            colors.muted_foreground.opacity(0.7)
        } else {
            colors.muted_foreground
        };
        let label = match id {
            "find-match-case" => crate::i18n::t("Match case", cx),
            "find-whole-word" => "Whole word",
            "find-toggle-replace" => "Toggle replace",
            "find-previous" => crate::i18n::t("Previous match", cx),
            "find-next" => crate::i18n::t("Next match", cx),
            "find-close" => crate::i18n::t("Close", cx),
            "find-replace" => crate::i18n::t("Replace", cx),
            _ => crate::i18n::t("Replace all", cx),
        };
        div()
            .id(id)
            .a11y_button(label)
            .when(
                matches!(
                    id,
                    "find-match-case" | "find-whole-word" | "find-toggle-replace"
                ),
                |view| view.aria_toggled(crate::ui::a11y::toggled(active)),
            )
            .a11y_disabled(disabled)
            .p(px(2.))
            .rounded(radius::FULL)
            .flex_shrink_0()
            .when(active, |view| view.bg(colors.accent))
            .when(!disabled, |view| {
                view.cursor_pointer().hover(|view| view.bg(colors.accent))
            })
            .child(svg().path(icon).size(px(14.)).text_color(color))
    }
}

impl Focusable for FindBar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for FindBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let (active, total) = self
            .target
            .as_ref()
            .map(|target| target.status(cx))
            .unwrap_or_default();
        let count = if total > 0 {
            format!("{}/{}", active + 1, total)
        } else {
            "0/0".into()
        };
        let row = || {
            div()
                .h(px(28.))
                .rounded(radius::FULL)
                .flex()
                .items_center()
                .gap(px(6.))
                .px_3()
                .bg(colors.muted)
                .text_xs()
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .track_focus(&self.focus)
            .child(
                row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                if event.keystroke.key == "enter" {
                                    this.step(!event.keystroke.modifiers.shift, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .child(self.query.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(
                                Self::button(
                                    "find-match-case",
                                    "editor/TextFontIcon.svg",
                                    self.options.case_sensitive,
                                    false,
                                    colors,
                                    cx,
                                )
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.toggle_option(false, cx)),
                                ),
                            )
                            .child(
                                Self::button(
                                    "find-whole-word",
                                    "editor/TextSquareIcon.svg",
                                    self.options.whole_word,
                                    false,
                                    colors,
                                    cx,
                                )
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.toggle_option(true, cx)),
                                ),
                            )
                            .when(self.allow_replace, |view| {
                                view.child(
                                    Self::button(
                                        "find-toggle-replace",
                                        "editor/Exchange01Icon.svg",
                                        self.show_replace,
                                        false,
                                        colors,
                                        cx,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.show_replace = !this.show_replace;
                                            if this.show_replace {
                                                this.replacement.focus_handle(cx).focus(window, cx);
                                            }
                                            cx.notify();
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(colors.muted_foreground)
                            .child(count),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(
                                Self::button(
                                    "find-previous",
                                    "editor/ArrowUp01Icon.svg",
                                    false,
                                    total == 0,
                                    colors,
                                    cx,
                                )
                                .when(total > 0, |view| {
                                    view.on_click(
                                        cx.listener(|this, _, _, cx| this.step(false, cx)),
                                    )
                                }),
                            )
                            .child(
                                Self::button(
                                    "find-next",
                                    "editor/ArrowDown01Icon.svg",
                                    false,
                                    total == 0,
                                    colors,
                                    cx,
                                )
                                .when(total > 0, |view| {
                                    view.on_click(cx.listener(|this, _, _, cx| this.step(true, cx)))
                                }),
                            ),
                    )
                    .child(
                        Self::button("find-close", "editor/XIcon.svg", false, false, colors, cx)
                            .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
                    ),
            )
            .when(self.allow_replace && self.show_replace, |view| {
                view.child(
                    row()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .capture_key_down(cx.listener(
                                    |this, event: &KeyDownEvent, _, cx| {
                                        if event.keystroke.key == "enter" {
                                            this.replace(
                                                event.keystroke.modifiers.secondary(cx),
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .child(self.replacement.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .child(
                                    Self::button(
                                        "find-replace",
                                        "editor/Exchange01Icon.svg",
                                        false,
                                        false,
                                        colors,
                                        cx,
                                    )
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.replace(false, cx)),
                                    ),
                                )
                                .child(
                                    Self::button(
                                        "find-replace-all",
                                        "editor/RepeatIcon.svg",
                                        false,
                                        false,
                                        colors,
                                        cx,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| this.replace(true, cx))),
                                ),
                        ),
                )
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::editor::model::EditorModel;

    fn options(case_sensitive: bool, whole_word: bool) -> FindOptions {
        FindOptions {
            case_sensitive,
            whole_word,
        }
    }

    #[test]
    fn block_changes_mark_added_rewritten_and_reformatted_blocks_and_where_blocks_were_removed() {
        let paragraph =
            |text: &str| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
        let document = |blocks: Vec<serde_json::Value>| {
            Document::parse(json!({"type": "doc", "content": blocks}).to_string().into()).unwrap()
        };
        let changes = |before: &[&str], after: &[&str]| {
            block_changes(
                &document(before.iter().map(|text| paragraph(text)).collect()),
                &document(after.iter().map(|text| paragraph(text)).collect()),
            )
        };
        assert_eq!(changes(&["A", "B", "C"], &["A", "C"]), (vec![], vec![1]));
        assert_eq!(changes(&["A", "B", "C"], &["A", "B"]), (vec![], vec![2]));
        assert_eq!(changes(&["A", "B"], &["A", "X", "B"]), (vec![1], vec![]));
        assert_eq!(
            changes(&["A", "B", "C"], &["A", "X", "C"]),
            (vec![1], vec![])
        );
        assert_eq!(changes(&["A", "B"], &["A", "B"]), (vec![], vec![]));
        let bold = json!({"type": "paragraph", "content": [{"type": "text", "marks": [{"type": "bold"}], "text": "A"}]});
        assert_eq!(
            block_changes(&document(vec![paragraph("A")]), &document(vec![bold])),
            (vec![0], vec![])
        );
        let list = json!({"type": "bulletList", "content": [{"type": "listItem", "content": [paragraph("A")]}]});
        assert_eq!(
            block_changes(&document(vec![paragraph("A")]), &document(vec![list])),
            (vec![0], vec![])
        );
        let many = |prefix: &str| {
            (0..300)
                .map(|index| format!("{prefix}{index}"))
                .collect::<Vec<_>>()
        };
        let (old, new) = (many("old"), many("new"));
        let old = old.iter().map(String::as_str).collect::<Vec<_>>();
        let new = new.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(changes(&old, &new), ((0..300).collect(), vec![]));
    }

    #[test]
    fn a_carried_selection_counts_everything_inside_an_unknown_inline_node() {
        let document = |parts: &[&str]| {
            let parts: Vec<_> = parts
                .iter()
                .map(|part| match part.strip_prefix('#') {
                    Some(text) => {
                        json!({"type": "widget", "content": [{"type": "text", "text": text}]})
                    }
                    None => json!({"type": "text", "text": part}),
                })
                .collect();
            let next = json!({"type": "paragraph", "content": [{"type": "text", "text": "Next"}]});
            let paragraph = json!({"type": "paragraph", "content": parts});
            let doc = json!({"type": "doc", "content": [paragraph, next]});
            Document::parse(doc.to_string().into()).unwrap()
        };
        let widget = document(&["keep", "#nested", " tail"]);
        let longer = document(&["Now keep", "#nested longer", " tail"]);
        let removed = document(&["keep tail"]);
        for (old, new, anchor, head) in [
            (&widget, &removed, (18, 10), (18, 10)),
            (&widget, &removed, (22, 14), (24, 16)),
            (&widget, &longer, (18, 29), (18, 29)),
            (&widget, &longer, (13, 24), (13, 24)),
            (&widget, &longer, (8, 24), (8, 24)),
            (&widget, &longer, (5, 9), (13, 24)),
            (&widget, &longer, (24, 35), (20, 31)),
            (&removed, &widget, (10, 18), (10, 18)),
        ] {
            let selection = Selection {
                anchor: anchor.0,
                head: head.0,
            };
            let carried = carry_selection(old, new)(selection).unwrap();
            assert_eq!(
                (carried.anchor, carried.head),
                (anchor.1, head.1),
                "{anchor:?} {head:?}"
            );
            assert!(new.resolve(carried.head).is_ok());
        }
    }

    #[test]
    fn a_carried_selection_stays_with_its_text() {
        let document = |lines: Vec<String>| {
            let items = lines
                .iter()
                .map(|line| {
                    let text = (!line.is_empty()).then(|| json!({"type": "text", "text": line}));
                    json!({"type": "listItem", "content": [
                        {"type": "paragraph", "content": text.as_slice()}
                    ]})
                })
                .collect::<Vec<_>>();
            let list =
                json!({"type": "doc", "content": [{"type": "bulletList", "content": items}]});
            Document::parse(list.to_string().into()).unwrap()
        };
        let carried = |before: &[&str], after: &[&str]| {
            let plain = |line: &str| line.replace(['|', '[', ']'], "");
            let old = document(before.iter().map(|line| plain(line)).collect());
            let new = document(after.iter().map(|line| line.to_string()).collect());
            let at = |mark: char| {
                textblock_ranges(&old)
                    .into_iter()
                    .zip(before)
                    .find_map(|(range, line)| {
                        let marked = line.find(mark)?;
                        Some(range.start + plain(&line[..marked]).encode_utf16().count())
                    })
            };
            let selection = Selection {
                anchor: at('|').or(at('[')).unwrap(),
                head: at('|').or(at(']')).unwrap(),
            };
            let carried = carry_selection(&old, &new)(selection).unwrap();
            let marks = if carried.is_empty() {
                vec![(carried.head, "|")]
            } else if carried.anchor < carried.head {
                vec![(carried.head, "]"), (carried.anchor, "[")]
            } else {
                vec![(carried.anchor, "["), (carried.head, "]")]
            };
            let mut lines: Vec<_> = after.iter().map(|line| line.to_string()).collect();
            for (range, line) in textblock_ranges(&new).into_iter().zip(&mut lines) {
                for (position, mark) in &marks {
                    if (range.start..=range.end).contains(position) {
                        let byte = crate::editor::document::utf8(line, position - range.start);
                        line.insert_str(byte.unwrap(), mark);
                    }
                }
            }
            lines
        };

        assert_eq!(
            carried(&["A", "B|", "C"], &["X", "A", "Y", "B", "C!"]),
            ["X", "A", "Y", "B|", "C!"]
        );
        assert_eq!(
            carried(&["A", "", "B", "|", "C"], &["X", "A", "", "B", "", "C", ""]),
            ["X", "A", "", "B", "|", "C", ""]
        );
        assert_eq!(
            carried(&["A", "Hello |world"], &["A", "👋 Oh, Hello world"]),
            ["A", "👋 Oh, Hello |world"]
        );
        assert_eq!(carried(&["👩‍👩‍👧|"], &["👩‍👩‍👦 한글"]), ["👩‍👩‍👦 한글|"]);
        assert_eq!(
            carried(
                &["one", "]two", "three["],
                &["zero", "one", "two", "new", "three"]
            ),
            ["zero", "one", "]two", "new", "three["]
        );
        assert_eq!(
            carried(&["the [quick] fox"], &["the slow fox"]),
            ["the slow| fox"]
        );
        assert_eq!(
            carried(&["foo |bar baz"], &["FOO! bar BAZ"]),
            ["FOO! |bar BAZ"]
        );
        assert_eq!(
            carried(&["foo [bar] baz"], &["FOO! bar BAZ"]),
            ["FOO! [bar] BAZ"]
        );
        for (before, after) in [
            ("!|👩", "\u{0600}👩|?"),
            ("a [👩 b] c", "x \u{0600}👩[ b] y"),
            ("a ]b 👩[ c", "x ]b \u{0600}👩[ y"),
            ("x น| ก", "y นำ| ข"),
            ("x [กน] ก", "y [ก]นำ ข"),
            ("x ]กน[ ก", "y ]ก[นำ ข"),
        ] {
            let merged = after.replace(['|', '[', ']'], "");
            assert_eq!(carried(&[before], &[&merged]), [after]);
        }
        for (before, edited, added) in [
            ("Call Sam| today", "Email Sam| tomorrow", "Done"),
            ("Call [Sam] today.", "Email [Sam] tomorrow.", "Done."),
            ("Call ]Sam[ today", "Email ]Sam[ tomorrow", "Clear"),
            ("明日の会議|は中止", "今日の会議|を開催", "完了"),
            ("Call Sam| today", "Email Bob| tomorrow", "Done"),
            ("Call [Sam today]", "Email Bob tomorrow|", "Clear"),
            ("Call ]Sam today[", "Email |Bob tomorrow", "Clear"),
            ("내일 회의| 준비", "모레 점심| 약속", "내용"),
        ] {
            let merged = edited.replace(['|', '[', ']'], "");
            assert_eq!(
                carried(&["A", before, "C"], &["A", &merged, added, "C"]),
                ["A", edited, added, "C"]
            );
            assert_eq!(
                carried(&["A", before, "C"], &["A", added, &merged, "C"]),
                ["A", added, edited, "C"]
            );
        }
        for (before, after) in [
            (
                "Call |Sam after the planning meeting",
                vec!["Call |Sam", "after the planning meeting"],
            ),
            (
                "Call [Sam] after the planning meeting",
                vec!["Call [Sam]", "after the planning meeting"],
            ),
            (
                "Call ]Sam after[ the planning meeting",
                vec!["Call ]Sam", "after[ the planning meeting"],
            ),
            (
                "Call Sam after |the planning meeting",
                vec!["Call Sam", "after |the planning meeting"],
            ),
            (
                "Buy milk and b|read and call the bank",
                vec!["Buy milk", "and b|read", "and call the bank"],
            ),
            (
                "내일 |회의 준비를 하고 보고서 보내기",
                vec!["내일 |회의", "준비를 하고 보고서 보내기"],
            ),
            ("会議|の後に資料を送る", vec!["会議|の後", "に資料を送る"]),
            (
                "ประชุม|พรุ่งนี้ส่งเอกสารให้ลูกค้า",
                vec!["ประชุม|พรุ่งนี้", "ส่งเอกสารให้ลูกค้า"],
            ),
            ("Status: [!OK!] today", vec!["Status: [!👍!] today"]),
            ("สรุป[โครงการ]ใหม่", vec!["ตอบอีเมลของผู้จัดการ|"]),
            ("明日の[会議]を準備", vec!["来週の会社|を見学"]),
            (
                "Ask Bob about the [price]",
                vec!["Ask Bob about", "the [price] on the invoice"],
            ),
            (
                "Pay the [rent and invoice]",
                vec!["Pay", "the [rent and invoice] before we hire"],
            ),
            ("ประชุม[วันนี้]", vec!["ประชุม", "วันนี้และพรุ่งนี้|"]),
            ("ประชุม]วันนี้[", vec!["ประชุม|", "วันนี้และพรุ่งนี้"]),
            (
                "[the team] meets today",
                vec!["the new staff and the team|", "meets today"],
            ),
            ("[วันนี้]ประชุม", vec!["วันพรุ่งนี้|และวันนี้", "ประชุม"]),
            ("]วันนี้[ประชุม", vec!["|วันพรุ่งนี้และวันนี้", "ประชุม"]),
            (
                "Status: [!OK!] today",
                vec!["Status: [!👍!] today, was !OK!"],
            ),
        ] {
            let merged: Vec<_> = after
                .iter()
                .map(|line| line.replace(['|', '[', ']'], ""))
                .collect();
            let merged: Vec<_> = merged.iter().map(String::as_str).collect();
            assert_eq!(carried(&[before], &merged), after);
        }
        for (before, after) in [
            (
                ["Call Sam [about the launch", "Review] the budget"],
                ["Ask Bob for the invoice", "Review| the budget"],
            ),
            (
                ["Call [Sam now", "Review the] budget"],
                ["Call [Sam later", "Review the] budget"],
            ),
            (
                ["Call ]Sam", "Review the[ budget"],
                ["Email ]Sam", "Review the[ budget"],
            ),
        ] {
            assert_eq!(
                carried(
                    &before,
                    &after
                        .map(|line| line.replace(['|', '[', ']'], ""))
                        .each_ref()
                        .map(String::as_str)
                ),
                after
            );
        }
        assert_eq!(
            carried(
                &["[Sam and Margaret", "Review] the budget"],
                &["Sam and", "Margaret", "Review the budget"]
            ),
            ["[Sam and", "Margaret", "Review] the budget"]
        );
        assert_eq!(carried(&["A", "B|", "C"], &["A", "C"]), ["A|", "C"]);
        assert_eq!(carried(&["B|", "C"], &["C"]), ["|C"]);
        assert_eq!(carried(&["[A", "B]", "C"], &["A", "C"]), ["[A]", "C"]);
        assert_eq!(carried(&["A", "[B]", "C"], &["A", "C"]), ["A|", "C"]);
        assert_eq!(
            carried(&["[A", "B", "C]", "D"], &["A", "C", "D"]),
            ["[A", "C]", "D"]
        );

        let lines: Vec<_> = (0..600)
            .map(|line| if line % 2 == 0 { "" } else { "same" })
            .collect();
        let before = [&["first"], &lines[..400], &["|"], &lines[400..], &["last"]].concat();
        let after = [
            &["new", "1st"],
            &lines[..400],
            &[""],
            &lines[400..],
            &["end"],
        ]
        .concat();
        let mut marked = after.clone();
        marked[402] = "|";
        assert_eq!(carried(&before, &after), marked);
    }

    #[test]
    fn matching_folds_case_trims_the_query_and_respects_word_boundaries() {
        let text = "Plan the plan; PLANNED planning_x plan";
        let starts = |query: &str, options: FindOptions| -> Vec<usize> {
            text_matches(text, query, options)
                .into_iter()
                .map(|range| range.start)
                .collect()
        };
        assert_eq!(starts("  plan ", options(false, false)), [0, 9, 15, 23, 34]);
        assert_eq!(starts("plan", options(true, false)), [9, 23, 34]);
        assert_eq!(starts("plan", options(false, true)), [0, 9, 34]);
        assert_eq!(starts("plan", options(true, true)), [9, 34]);
        assert!(starts("   ", options(false, false)).is_empty());
        let ranges = text_matches("İstanbul ß", "i̇stanbul", options(false, false));
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], 0..9);
    }

    #[test]
    fn document_matches_are_utf16_positions_across_nested_blocks() {
        let document = Document::parse(
            json!({"type":"doc","content":[
                {"type":"paragraph","content":[{"type":"text","text":"😀 Alpha"},
                    {"type":"mention-@","attrs":{"id":"h","type":"human","label":"Alpha"}},
                    {"type":"text","text":" alpha"}]},
                {"type":"bulletList","content":[{"type":"listItem","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"ALPHA"}]}]}]}
            ]})
            .to_string()
            .into(),
        )
        .unwrap();
        let matches = document_matches(&document, "alpha", FindOptions::default());
        assert_eq!(matches, [4..9, 11..16, 20..25]);
        let mut model = EditorModel::new(document);
        model.replace(matches[2].clone(), "beta").unwrap();
        assert!(
            model
                .document
                .serialize()
                .unwrap()
                .contains("\"text\":\"beta\"")
        );
    }

    #[test]
    fn transcript_matches_belong_to_the_word_they_start_in() {
        let words = ["Hello", "world.", "Hello", "again"];
        assert_eq!(
            transcript_matches(&words, "hello", FindOptions::default()),
            [0, 2]
        );
        assert_eq!(
            transcript_matches(&words, "world. hello", FindOptions::default()),
            [1]
        );
        assert_eq!(
            highlight_ranges("Hello, hello", "hello lo", FindOptions::default()),
            [0..5, 7..12]
        );
    }
}
