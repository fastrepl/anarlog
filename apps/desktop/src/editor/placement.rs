use std::{cell::LazyCell, collections::HashMap, ops::Range};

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
                1 => now
                    .iter()
                    .position(|line| line == text)
                    .filter(|&index| !gains_a_copy(text, (old, line), (now, index))),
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
            let found = (part == 1)
                .then(|| copies_of(text, &now[first..=last]))
                .flatten();
            if found.is_some_and(|(_, _, is_repeated)| is_repeated) {
                return None;
            }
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
                    let kept = found.and_then(|((line, at), skipped, _)| {
                        let (index, at) = (first + line, at.checked_sub(skipped)?);
                        let is_whole = now[index].get(at..)?.starts_with(text);
                        is_whole.then_some((index, at + head.len()))
                    });
                    match kept {
                        Some(kept) if is_repeated || (kept != start && kept != end) => kept,
                        _ if is_repeated => return None,
                        _ if is_start => end,
                        _ => start,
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
    let mut has_one_letter = false;
    old.zip(new)
        .take_while(|(old, new)| old == new)
        .map(|(word, _)| word)
        .filter(|word| word.contains(char::is_alphanumeric))
        .any(|word| {
            let is_unspaced = word.starts_with(|letter| ('\u{e00}'..='\u{9fff}').contains(&letter));
            !is_unspaced
                || word.chars().nth(1).is_some()
                || std::mem::replace(&mut has_one_letter, true)
        })
}

fn copies_of(text: &str, lines: &[String]) -> Option<((usize, usize), usize, bool)> {
    let is_word = |part: &str| {
        part.contains(|letter: char| {
            letter.is_alphanumeric() || ('\u{1f000}'..='\u{1faff}').contains(&letter)
        })
    };
    let mut parts = text
        .split_word_bound_indices()
        .filter(|(_, part)| is_word(part));
    let (from, only) = parts.next()?;
    let (to, last) = parts.next_back().unwrap_or((from, only));
    let words = &text[from..to + last.len()];
    let takes_particles =
        words.contains(' ') && words.ends_with(|letter| ('가'..='힣').contains(&letter));
    let borders = LazyCell::new(|| borders_of(words.as_bytes()));
    let copy_after = |line: &str, from: usize| {
        let edges = || {
            let (mut start, mut checked) = (0, 0);
            let mut edges = line.split_word_bound_indices().peekable();
            move |at: usize| {
                if let Some(space) = line[checked..at].rfind(' ') {
                    start = checked + space;
                    edges = line[start..].split_word_bound_indices().peekable();
                }
                checked = at;
                while edges.next_if(|(edge, _)| start + edge < at).is_some() {}
                at == line.len() || edges.peek().is_some_and(|(edge, _)| start + edge == at)
            }
        };
        let (mut is_start, mut is_end) = (edges(), edges());
        let first = from + line[from..].find(words)?;
        let mut matched = 0;
        line.bytes()
            .enumerate()
            .skip(first)
            .find_map(|(index, byte)| {
                while matched > 0 && words.as_bytes().get(matched) != Some(&byte) {
                    matched = borders[matched - 1];
                }
                matched += usize::from(words.as_bytes()[matched] == byte);
                let end = index + 1;
                let at = (matched == words.len()).then(|| end - words.len())?;
                (is_start(at) && (takes_particles || is_end(end))).then_some(at)
            })
    };
    let (index, at) = lines
        .iter()
        .enumerate()
        .find_map(|(index, line)| Some((index, copy_after(line, 0)?)))?;
    let next = at + words.chars().next()?.len_utf8();
    let is_repeated = copy_after(&lines[index], next).is_some()
        || lines[index + 1..]
            .iter()
            .any(|line| copy_after(line, 0).is_some());
    Some(((index, at), from, is_repeated))
}

fn borders_of(words: &[u8]) -> Vec<usize> {
    let mut borders = vec![0; words.len()];
    for at in 1..words.len() {
        let mut kept = borders[at - 1];
        while kept > 0 && words[kept] != words[at] {
            kept = borders[kept - 1];
        }
        borders[at] = kept + usize::from(words[kept] == words[at]);
    }
    borders
}

fn gains_a_copy(
    text: &str,
    (old, line): (&[String], usize),
    (now, index): (&[String], usize),
) -> bool {
    let is_copied = |lines: &[String]| copies_of(text, lines).is_some();
    let (is_above, is_below) = (is_copied(&now[..index]), is_copied(&now[index + 1..]));
    if !(is_above || is_below) || is_copied(&old[..line]) || is_copied(&old[line + 1..]) {
        return false;
    }
    let mut counts = HashMap::new();
    for line in now {
        *counts.entry(line).or_insert(0) += 1;
    }
    let is_apart = |lines: &mut dyn Iterator<Item = (&String, &String)>| {
        lines
            .take_while(|(old, now)| old == now)
            .any(|(_, line)| line.contains(char::is_alphanumeric) && counts[line] == 1)
    };
    is_above && !is_apart(&mut old[..line].iter().rev().zip(now[..index].iter().rev()))
        || is_below && !is_apart(&mut old[line + 1..].iter().zip(&now[index + 1..]))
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
            ("T/Alpha |beta", "T/Alpha Alpha |beta beta"),
            ("T/Alpha |beta", "T/Alpha |beta and Alphabet"),
            ("T/in|", "T/in| winter, indoors"),
            ("T/회의|", "T/회의|록은 회의실에"),
            ("T/A、|B", "T/A、|X、B"),
            ("T/今天|开会", "T/今天|明天开会"),
            ("T/-|", "T/-| a - b"),
            ("T/n|", "T/n| đến"),
            ("T/n|", "T/n| đe\u{302}\u{301}n"),
            ("T/A/Alpha |beta/C", "T/A/Alpha |beta/C/Alpha beta more"),
            ("T/A/Alpha |beta/C", "T/Alpha beta more/A/Alpha |beta/C"),
            (
                "T/Alpha |beta/Alpha beta more",
                "T/Alpha |beta/Alpha beta more/New",
            ),
            ("T/Alpha |beta", "T/Alpha |beta/We like beta and Alpha"),
            ("Al|pha/Body", "Al|pha/Alpha more/Body"),
            ("T/one |one", "T/one |one anyone one"),
            ("T/one <one>", "T/one <one>/anyone one"),
            ("T/anyone |a", "T/anyone anyone |a"),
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
            ("T/Alpha |beta", "T/Alpha beta Alpha beta."),
            ("T/Alpha |beta", "T/New Alpha beta Alpha beta"),
            ("T/Alpha |beta", "T/Alpha beta Alpha beta beta"),
            ("T/Alpha |beta.", "T/Alpha beta, Alpha beta."),
            ("T/Alpha beta|", "T/Alpha beta and Alpha beta too"),
            ("T/Alpha <beta>", "T/Alpha beta Alpha beta more"),
            ("T/a b |a", "T/a b a b a a"),
            ("T/né |ok", "T/né ok and né ok too"),
            ("T/회의 |준비", "T/회의 준비와 회의 준비 더"),
            ("T/😀|", "T/😀 and 😀 too"),
            ("T/Alpha |beta", "T/Alpha beta/Alpha beta more"),
            ("T/A/Alpha <beta>/C", "T/A/Alpha beta more/Alpha beta/C"),
            ("T/Alpha |beta/", "T/Alpha beta//Alpha beta more/"),
            ("T/Alpha beta|/C", "T/Alpha beta/C/Alpha beta more/C"),
            ("T/one |one", "T/one one anyone one one"),
            ("T/one <one>", "T/anyone one one one one"),
            ("T/one |one", "T/one one/anyone one one"),
            ("T/one <one>", "T/anyone one one/one one"),
            ("T/né |né", "T/né né anné né né"),
            (
                "T/ne\u{301} |ne\u{301}",
                "T/ne\u{301} ne\u{301} anne\u{301} ne\u{301} ne\u{301}",
            ),
            (
                "T/đe\u{302}\u{301}n|",
                "T/đe\u{302}\u{301}n rồi đe\u{302}\u{301}n nữa",
            ),
        ] {
            let ((before, selection), (after, _)) = (marked(old), marked(new));
            let selection = selection.unwrap();
            let followed = follow_selection(&before, &after, selection);
            assert_eq!(followed, None, "{old} to {new}");
        }
    }
}
