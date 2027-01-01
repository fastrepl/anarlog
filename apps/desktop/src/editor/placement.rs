use std::ops::Range;

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use super::{
    clipboard::text_for_range,
    document::{Document, inline_text, utf8},
    find::textblocks,
    model::Selection,
};

struct Lines {
    ranges: Vec<Range<usize>>,
    texts: Vec<String>,
}

impl Lines {
    fn of(document: &Document) -> Self {
        let (ranges, texts) = textblocks(document)
            .into_iter()
            .map(|(range, block)| (range, inline_text(&block.children)))
            .unzip();
        Self { ranges, texts }
    }

    fn follow(&self, new: &Self, position: usize, is_start: bool) -> Option<usize> {
        let line = self.ranges.partition_point(|range| range.end < position);
        let offset = position.checked_sub(self.ranges.get(line)?.start)?;
        let text = &self.texts[line];
        let (head, tail) = text.split_at(utf8(text, offset).ok()?);
        let part = usize::from(line > 0);
        let (old, now) = (self.part(part), new.part(part));
        let line = line - part;
        let above = Some(line).filter(|&index| index < now.len() && old[..line] == now[..index]);
        let below = (line + now.len())
            .checked_sub(old.len())
            .filter(|&index| old[line + 1..] == now[index + 1..]);
        let copies = |lines: &[String]| lines.iter().filter(|line| *line == text).count();
        let (index, byte) = if copies(old) == copies(now) {
            let index = match copies(now) {
                1 => now.iter().position(|line| line == text),
                _ => above.into_iter().chain(below).find(|&i| now[i] == *text),
            };
            (index?, head.len())
        } else {
            let (first, last) = above.zip(below).filter(|(first, last)| first <= last)?;
            if copies(now) > copies(old) {
                return None;
            }
            let fits = |&(index, byte): &(usize, usize)| {
                GraphemeCursor::new(byte, now[index].len(), true).is_boundary(&now[index], 0)
                    == Ok(true)
            };
            let start = now[first]
                .strip_prefix(head)
                .map(|_| (first, head.len()))
                .filter(fits);
            let end = now[last]
                .strip_suffix(tail)
                .map(|kept| (last, kept.len()))
                .filter(fits);
            match (start, end) {
                (Some(start), Some(end)) => {
                    let (before, after) = if first == last && end < start {
                        let shared = &now[first][end.1..start.1];
                        (shared, shared)
                    } else {
                        (&now[last][..end.1], &now[first][start.1..])
                    };
                    let is_repeated = part == 1
                        && (shares_a_word(
                            head.split_word_bounds().rev(),
                            before.split_word_bounds().rev(),
                        ) || shares_a_word(
                            tail.split_word_bounds(),
                            after.split_word_bounds(),
                        ));
                    let kept_whole = (now[first].starts_with(text), now[last].ends_with(text));
                    match (is_repeated, kept_whole) {
                        (false, _) if is_start => end,
                        (false, _) | (true, (true, false)) => start,
                        (true, (false, true)) => end,
                        (true, _) => return None,
                    }
                }
                (start, end) => start
                    .or(end)
                    .filter(|&(index, _)| is_edited(text, &now[index]))?,
            }
        };
        Some(new.ranges[part + index].start + now[index][..byte].encode_utf16().count())
    }

    fn part(&self, part: usize) -> &[String] {
        let (title, body) = self.texts.split_at(self.texts.len().min(1));
        [title, body][part]
    }
}

fn shares_a_word<'a>(
    old: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
) -> bool {
    old.zip(new)
        .take_while(|(old, new)| old == new)
        .any(|(word, _)| word.contains(char::is_alphanumeric))
}

fn is_edited(old: &str, new: &str) -> bool {
    let shared = |pairs: &mut dyn Iterator<Item = (char, char)>| {
        pairs
            .take_while(|(old, new)| old == new)
            .map(|(old, _)| old.len_utf8())
            .sum::<usize>()
    };
    let start = shared(&mut old.chars().zip(new.chars()));
    let end = shared(&mut old[start..].chars().rev().zip(new[start..].chars().rev()));
    let kept = start + end;
    2 * kept >= old.len()
}

pub fn follow_selection(old: &Document, new: &Document, selection: Selection) -> Option<Selection> {
    let start = Selection::caret(new.first_caret());
    if selection == Selection::caret(old.first_caret()) {
        return Some(start);
    }
    let (before, after) = (Lines::of(old), Lines::of(new));
    let Selection { anchor, head } = selection;
    if !selection.is_empty()
        && let Some(kept_anchor) = before.follow(&after, anchor, anchor < head)
        && let Some(kept_head) = before.follow(&after, head, head < anchor)
    {
        let kept = Selection {
            anchor: kept_anchor,
            head: kept_head,
        };
        let text = text_for_range(old, selection.range()).ok();
        if text.is_some() && text == text_for_range(new, kept.range()).ok() {
            return Some(kept);
        }
    }
    let in_title = before.ranges.first().is_none_or(|title| head <= title.end);
    before
        .follow(&after, head, false)
        .map(Selection::caret)
        .or(in_title.then_some(start))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_selection_follows_its_text_or_reports_that_it_is_gone() {
        let document = |text: &str| {
            let blocks: Vec<_> = text
                .split('/')
                .map(|line| {
                    let text = (!line.is_empty()).then(|| json!({"type": "text", "text": line}));
                    json!({"type": "paragraph", "content": text.as_slice()})
                })
                .collect();
            Document::parse(json!({"type": "doc", "content": blocks}).to_string().into()).unwrap()
        };
        let marked = |text: &str| {
            let at = |mark| {
                let before = text[..text.find(mark)?].replace('<', "");
                Some(1 + before.encode_utf16().count() + before.matches('/').count())
            };
            let selection = at('|').or(at('>')).map(|head| Selection {
                anchor: at('<').unwrap_or(head),
                head,
            });
            (document(&text.replace(['<', '>', '|'], "")), selection)
        };
        for (old, new) in [
            ("T/One/Tw|o/Three", "T/Zero/One more/Tw|o/Three more"),
            ("T/One/회|의 😀", "T/😀/One/회|의 😀"),
            ("T/Body|", "T/Body| more"),
            ("T/Body|", "T/My Body|"),
            ("T/Bo|dy", "T/My Bo|dy"),
            ("T/Hi Ana|", "T/Hi dear friend Ana|"),
            ("T/Body|", "T/Body|/New"),
            ("T/One/|Two", "T/One/New/|Two"),
            ("T/One/We sh|ip", "T/One/We/ sh|ip"),
            ("T/Same/Mid/Sa|me/End", "T/Same/Sa|me/End"),
            ("T/Same/Mid/<Same>/End", "T/New/Same/Mid/<Same>/End"),
            ("T/Same/Sa|me/End", "T/Same/New/Sa|me/End"),
            ("T/One/|", "T/One more/|"),
            ("T/|", "T/|New"),
            ("T/Same/Sa|me/End", "T/Same/Sa|me/End more"),
            ("T/Same/Sa|me/End", "T/New/Same/Sa|me/End"),
            ("T/Sa|me/Mid/Same", "T/Sa|me/Mid/New/Same"),
            ("T/One <two> three", "T/One new <two> three"),
            ("T/One <two> three", "T/One <two>! three"),
            ("T/One <two> three", "T/Zero/One <two> three"),
            ("T/Zero/One <two> three", "T/One <two> three"),
            ("T/One <two/Three> four", "T/New/One <two/Three> four"),
            ("T/<Two> three", "T/New <Two> three"),
            ("T/One <two> three", "T/One twelve| three"),
            ("T/n|a", "T/n\u{303}|a"),
            ("Ti|tle/Body", "Ti|tle/Body more"),
            ("Ti|tle/Body", "|Other/Body"),
            ("Title|/Body", "Title| two/Body"),
            ("Ti|tle/Body", "Ti|tle/Title/Body"),
            ("Title/Bo|dy", "Other/Title/Bo|dy"),
            ("Same/Sa|me/End", "Other/Sa|me/End"),
            ("T/Alpha |beta", "T/Alpha Alpha |beta"),
            ("T/Alpha |beta", "T/Alpha |beta beta"),
            ("T/Alpha |beta", "T/Alpha |X beta"),
            ("T/Alpha |beta", "T/Alpha |a beta"),
            ("T/Alpha |beta", "T/Alpha | beta"),
            ("T/Alpha |beta", "T/Alpha/Alpha |beta"),
            ("T/Hel|lo", "T/Hel|llo"),
            ("T/Call Ana|", "T/Call Ana| and email Ana"),
            ("T/<Alpha> beta", "T/Alpha <Alpha> beta"),
            ("T/회의 |준비 😀", "T/회의 회의 |준비 😀"),
            ("Al|pha/Body", "Al|pha Alpha/Body"),
        ] {
            let ((before, selection), (after, expected)) = (marked(old), marked(new));
            let selection = selection.unwrap();
            let followed = follow_selection(&before, &after, selection);
            assert_eq!(followed, expected, "{old} to {new}");
            let turned = |Selection { anchor, head }| Selection {
                anchor: head,
                head: anchor,
            };
            if let Some(expected) = expected.filter(|expected| !expected.is_empty()) {
                let followed = follow_selection(&before, &after, turned(selection));
                assert_eq!(followed, Some(turned(expected)), "{old} to {new}, backward");
            }
        }
        for (old, new) in [
            ("T/Same/Sa|me/Same", "T/Same/Same"),
            ("T/Sa|me", "T/Same/Same"),
            ("T/Same/Mid/Sa|me/End", "T/Same/End"),
            ("T/Sa|me/Mid/Same/End", "T/Same/End"),
            ("T/Same/Mid/<Same>/End", "T/Same/End"),
            ("T/<Same>/Mid/Same/End", "T/Same/End"),
            ("T/Same/Mid/Sa|me/End", "T/Same more/End"),
            ("T/One/Two|/Three", "T/One/Four/Three"),
            ("T/Bo|dy", "T"),
            ("T/Alpha beta|", "T/A"),
            ("T/Alpha beta|", "T/"),
            ("T/One/Tw|o", "T/One"),
            ("T/Same/Sa|me/Same/End", "T/Same/Same/Finish"),
            ("T/A/B/A|/B", "T/A/B/A/B/A/B"),
            ("T/One/Tw|o/Three", "T/One/Three"),
            ("T/- Ana: 08/- Ana: 10|", "T/- Ana: 08"),
            ("T/One|", "T"),
            ("T/One/|", "T/Other/New words"),
            ("T/One/|/Three", "T/One/Three"),
            ("T/On|e", "New title/All new/Text"),
            ("T/Alpha |beta", "T/Alpha beta Alpha beta"),
            ("T/Alpha beta|", "T/Alpha beta Alpha beta"),
            ("T/|Alpha beta", "T/Alpha beta Alpha beta"),
            ("T/<Alpha> beta", "T/Alpha beta Alpha beta"),
            ("T/One two |three", "T/One two two three"),
            ("T/One two |two three", "T/One two three"),
            ("T/One two |three", "T/One two /two three"),
            ("T/회의 |준비 😀", "T/회의 준비 😀 회의 준비 😀"),
            ("T/会議|記録", "T/会議記録会議記録"),
        ] {
            let ((before, selection), (after, _)) = (marked(old), marked(new));
            let selection = selection.unwrap();
            let followed = follow_selection(&before, &after, selection);
            assert_eq!(followed, None, "{old} to {new}");
        }
    }
}
