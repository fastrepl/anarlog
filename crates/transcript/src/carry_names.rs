use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::IdentityScope;
use crate::batch_refine::{
    BatchRefinementSource, MIN_REFINED_ASSIGNMENT_COVERAGE_RATIO, StoredSpeakerHint,
    StoredTranscriptWord, normalize_source_channel_text, parse_hint_value_for_render,
};

const MAX_PAUSE_MS: f64 = 1_000.0;
const TEXT_WINDOW_MS: f64 = 500.0;
const MIN_TEXT_AGREEMENT_RATIO: f64 = 0.5;
const MIN_HEARD_RATIO: f64 = 0.5;
const MAX_FRAGMENT_WORDS: usize = 3;
const MIC_CHANNEL: i64 = 0;
const REMOTE_CHANNEL: i64 = 1;
const MIXED_CHANNEL: i64 = 2;

#[derive(Debug, Default, PartialEq)]
pub struct CarriedNames {
    pub hints: Vec<StoredSpeakerHint>,
    pub unmatched_human_ids: Vec<String>,
}

pub fn carry_manual_names(
    sources: &[BatchRefinementSource],
    words: &[StoredTranscriptWord],
    hints: &[StoredSpeakerHint],
) -> CarriedNames {
    let next = read_speech(words, hints);
    let heard = Timeline::new(
        next.iter()
            .enumerate()
            .filter(|(_, word)| word.timed)
            .map(|(index, word)| (word.start, word.end, index)),
    );
    let mut unmatched = Vec::new();
    let mut names = Vec::new();
    let mut turns = Vec::new();
    let mut old = Vec::new();
    let mut placed_until = f64::NEG_INFINITY;
    let read: Vec<_> = sources
        .iter()
        .map(|source| read_speech(&source.words, &source.speaker_hints))
        .collect();
    let lone = read
        .iter()
        .filter(|words| words.iter().any(|word| !word.text.is_empty()))
        .count()
        == 1;
    for (at, (source, previous)) in sources.iter().zip(read).enumerate() {
        let (assignments, unreadable) = read_assignments(&source.speaker_hints, &previous);
        if unreadable {
            lose(&mut unmatched, "");
        }
        let mut owners = manual_owners(&assignments, &previous);
        let unclear = (lone || at > 0)
            && (fits_later(&previous, &next, &heard, true)
                || rests_on_one_word(&previous, &next, &heard));
        let anywhere = same_audio(previous.iter(), &next, &heard, |_, _| true);
        let whole = same_audio(previous.iter(), &next, &heard, compatible);
        let aligned = [MIC_CHANNEL, REMOTE_CHANNEL, MIXED_CHANNEL].map(|channel| {
            let said = previous.iter().filter(|word| word.channel == channel);
            anywhere && (whole || same_audio(said, &next, &heard, compatible))
        });
        let spoken = || previous.iter().filter(|word| word.usable);
        let after_the_others = spoken().all(|word| word.start >= placed_until);
        if aligned.contains(&true) {
            placed_until = spoken().fold(placed_until, |until, word| until.max(word.end));
        }
        let named = owners.clone();
        for (word, owner) in previous.iter().zip(&mut owners) {
            if (unclear || !(after_the_others && aligned[word.channel as usize] && word.usable))
                && let Some(owner) = owner.take()
            {
                lose(&mut unmatched, &assignments[owner].human_id);
            }
        }
        if aligned.contains(&true)
            && (after_the_others || !fits_later(&previous, &next, &heard, lone))
        {
            turns.extend(old_turns(&previous, &named, &owners, names.len()));
            old.extend(old_words(previous, &owners, names.len()));
        }
        names.extend(assignments.into_iter().map(|assignment| Name {
            single_turn: matches!(assignment.scope, IdentityScope::Words { .. }),
            human_id: assignment.human_id,
        }));
    }
    if names.is_empty() {
        return CarriedNames {
            hints: Vec::new(),
            unmatched_human_ids: unmatched,
        };
    }

    let spoken = Timeline::new(
        turns
            .iter()
            .enumerate()
            .map(|(index, turn)| (turn.start, turn.end, index)),
    );
    let known = Known::new(old, &next, &heard);
    let evidence: Vec<_> = (0..next.len())
        .map(|index| gather(index, &next, &heard, &turns, &spoken, &known, &names))
        .collect();
    let mut carried = resolve(&next, &evidence, &names);
    let clear = known.unname_unclear_words(&next, &heard, &names, &mut carried);

    for (evidence, carried) in evidence.iter().zip(&carried) {
        if carried.is_none() {
            for piece in &evidence.pieces {
                if let Some(owner) = piece.owner {
                    lose(&mut unmatched, &names[owner].human_id);
                }
            }
        }
    }
    let mut placed = HashSet::new();
    let mut absent = Vec::new();
    for turn in &turns {
        let Some(owner) = turn.owner else {
            continue;
        };
        let mut contested = false;
        let mut kept = false;
        for (index, overlap) in heard.over(turn.start, turn.end) {
            let word = &next[index];
            if !compatible(word.channel, turn.channel) {
                continue;
            }
            kept |= carried[index]
                .as_ref()
                .is_some_and(|name| name.human_id == names[owner].human_id);
            contested |= substantial(overlap, word.end - word.start, turn.end - turn.start);
        }
        if kept {
            placed.insert(owner);
        } else if contested || names[owner].single_turn {
            lose(&mut unmatched, &names[owner].human_id);
        } else {
            absent.push(owner);
        }
    }
    for owner in absent {
        if !placed.contains(&owner) {
            lose(&mut unmatched, &names[owner].human_id);
        }
    }

    let mut moved = Vec::new();
    let mut unnamed = Vec::new();
    let again = known.heard_again(&next, &heard);
    let taken: HashSet<_> = again.iter().flatten().copied().collect();
    let has_name = |index: usize, owner: usize| {
        carried[index]
            .as_ref()
            .is_some_and(|name| name.human_id == names[owner].human_id)
    };
    for ((old, again), follows) in known.words.iter().zip(again).zip(&known.follows) {
        let Some(owner) = old.owner else {
            continue;
        };
        if let Some(again) = again {
            if !has_name(again, owner) {
                lose(&mut unmatched, &names[owner].human_id);
            }
            continue;
        }
        let around = || {
            heard
                .over(old.start - TEXT_WINDOW_MS, old.end + TEXT_WINDOW_MS)
                .map(|(index, _)| (index, &next[index]))
        };
        if old.channel == MIC_CHANNEL {
            if *follows {
                continue;
            }
            if around()
                .any(|(_, word)| word.text == old.text && !compatible(word.channel, old.channel))
            {
                moved.push((old.start, old.end, owner));
            }
        }
        let mut nearby = around()
            .filter(|(index, word)| {
                at_once((word.start, word.end), (old.start, old.end))
                    || word.text == old.text && !taken.contains(index)
            })
            .peekable();
        if nearby.peek().is_some()
            && !nearby.any(|(index, word)| {
                !taken.contains(&index)
                    && compatible(word.channel, old.channel)
                    && has_name(index, owner)
            })
        {
            unnamed.push(owner);
        }
    }
    moved.sort_by(|left, right| left.0.total_cmp(&right.0));
    for pair in moved.windows(2) {
        if pair[1].0 - pair[0].1 <= MAX_PAUSE_MS {
            for (_, _, owner) in pair {
                lose(&mut unmatched, &names[*owner].human_id);
            }
        }
    }
    for owner in unnamed {
        lose(&mut unmatched, &names[owner].human_id);
    }
    for (index, name) in clear {
        carried[index] = Some(name);
    }

    CarriedNames {
        hints: write_hints(&next, &carried),
        unmatched_human_ids: unmatched,
    }
}

struct Speech<'a> {
    id: &'a str,
    text: String,
    start: f64,
    end: f64,
    channel: i64,
    provider_channel: Option<i64>,
    speaker: Option<i64>,
    interpolated: bool,
    restored: bool,
    timed: bool,
    usable: bool,
}

struct Assignment {
    human_id: String,
    scope: IdentityScope,
    manual: bool,
}

struct Name {
    human_id: String,
    single_turn: bool,
}

struct Turn {
    start: f64,
    end: f64,
    channel: i64,
    speaker: Option<i64>,
    owner: Option<usize>,
}

struct Old {
    text: String,
    start: f64,
    end: f64,
    channel: i64,
    interpolated: bool,
    owner: Option<usize>,
}

struct Known {
    words: Vec<Old>,
    times: Timeline,
    same: Vec<Option<usize>>,
    heard: Vec<bool>,
    extra: Vec<bool>,
    gone: Vec<bool>,
    disputed: Vec<bool>,
    echo: Vec<bool>,
    follows: Vec<bool>,
    separate: [bool; 3],
}

impl Known {
    fn new(words: Vec<Old>, next: &[Speech<'_>], heard: &Timeline) -> Self {
        let times = Timeline::new(
            words
                .iter()
                .enumerate()
                .map(|(index, word)| (word.start, word.end, index)),
        );
        let nearest_new: Vec<_> = words
            .iter()
            .map(|old| {
                heard
                    .over(old.start - TEXT_WINDOW_MS, old.end + TEXT_WINDOW_MS)
                    .map(|(index, _)| index)
                    .filter(|index| repeats(&next[*index], old))
                    .min_by(|left, right| {
                        apart(&next[*left], old).total_cmp(&apart(&next[*right], old))
                    })
            })
            .collect();
        let same: Vec<_> = next
            .iter()
            .enumerate()
            .map(|(index, word)| {
                if !word.timed {
                    return None;
                }
                times
                    .over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
                    .map(|(old, _)| old)
                    .filter(|old| nearest_new[*old] == Some(index))
                    .min_by(|left, right| {
                        apart(word, &words[*left]).total_cmp(&apart(word, &words[*right]))
                    })
            })
            .collect();
        let repeated: Vec<_> = nearest_new
            .iter()
            .enumerate()
            .map(|(old, nearest)| nearest.is_some_and(|index| same[index] == Some(old)))
            .collect();
        let (is_heard, extra): (Vec<_>, Vec<_>) = next
            .iter()
            .enumerate()
            .map(|(index, word)| {
                if !word.usable {
                    return (false, false);
                }
                let length = word.end - word.start;
                let mut again = false;
                for (at, overlap) in times.over(word.start, word.end) {
                    let old = &words[at];
                    if !compatible(word.channel, old.channel) {
                        continue;
                    }
                    if substantial(overlap, length, old.end - old.start) {
                        again |= same[index] == Some(at);
                    }
                }
                let spoken_before = |only_unrepeated: bool| {
                    let old = times
                        .over(word.start, word.end)
                        .filter(|(at, _)| !(only_unrepeated && repeated[*at]))
                        .map(|(at, _)| &words[at])
                        .filter(|old| compatible(word.channel, old.channel))
                        .map(|old| (old.start, old.end));
                    covered(old, word.start, word.end)
                };
                let spoken_now = heard
                    .over(word.start, word.end)
                    .filter(|(at, _)| *at != index && same[*at].is_some())
                    .map(|(at, _)| &next[at])
                    .filter(|other| compatible(word.channel, other.channel))
                    .map(|other| (other.start, other.end));
                let half = length * MIN_HEARD_RATIO;
                let extra = same[index].is_none() && spoken_before(true) < half;
                let talked_over = extra && covered(spoken_now, word.start, word.end) >= half;
                (again || spoken_before(false) >= half && !talked_over, extra)
            })
            .unzip();
        let gone: Vec<_> = words
            .iter()
            .zip(&repeated)
            .map(|(old, repeated)| {
                let reworded = heard
                    .over(old.start, old.end)
                    .filter(|(index, _)| is_heard[*index] && same[*index].is_none())
                    .map(|(index, _)| &next[index])
                    .filter(|word| compatible(word.channel, old.channel))
                    .map(|word| (word.start, word.end));
                !repeated
                    && covered(reworded, old.start, old.end)
                        < (old.end - old.start) * MIN_HEARD_RATIO
            })
            .collect();
        let collapsed = [MIC_CHANNEL, REMOTE_CHANNEL, MIXED_CHANNEL].map(|channel| {
            !next
                .iter()
                .any(|word| word.timed && compatible(word.channel, channel))
        });
        let separate = [MIC_CHANNEL, REMOTE_CHANNEL, MIXED_CHANNEL].map(|channel| {
            next.iter()
                .any(|word| word.timed && !word.restored && word.channel == channel)
        });
        let (on_both, follows): (Vec<_>, Vec<_>) = words
            .iter()
            .map(|old| {
                let first = times
                    .over(old.start, old.end)
                    .map(|(at, _)| &words[at])
                    .filter(|other| {
                        other.text == old.text && !compatible(other.channel, old.channel)
                    })
                    .map(|other| other.start)
                    .min_by(f64::total_cmp);
                (
                    first.is_some(),
                    first.is_some_and(|first| first < old.start),
                )
            })
            .unzip();
        let echoes = [MIC_CHANNEL, REMOTE_CHANNEL, MIXED_CHANNEL].map(|channel| {
            let (mut total, mut repeated) = (0, 0);
            for (old, follows) in words.iter().zip(&follows) {
                if old.channel == channel {
                    let length = old.text.chars().count();
                    total += length;
                    repeated += if *follows { length } else { 0 };
                }
            }
            repeated as f64 >= total as f64 * MIN_TEXT_AGREEMENT_RATIO
        });
        let echo: Vec<_> = words
            .iter()
            .zip(&on_both)
            .map(|(old, on_both)| *on_both && echoes[old.channel as usize])
            .collect();
        let disputed = next
            .iter()
            .enumerate()
            .map(|(index, word)| {
                let nearby = times.over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS);
                word.usable
                    && nearby
                        .map(|(at, _)| (&words[at], echo[at]))
                        .filter(|(old, _)| collapsed[old.channel as usize])
                        .any(|(old, echo)| {
                            let repeated = old.text == word.text;
                            let spare = || {
                                heard
                                    .over(old.start - TEXT_WINDOW_MS, old.end + TEXT_WINDOW_MS)
                                    .any(|(at, _)| {
                                        at != index
                                            && same[at].is_none()
                                            && next[at].text == word.text
                                    })
                            };
                            if same[index].is_some() {
                                return repeated && (!echo || spare());
                            }
                            let overlap = word.end.min(old.end) - word.start.max(old.start);
                            repeated
                                || substantial(overlap, word.end - word.start, old.end - old.start)
                                    && !echo
                        })
            })
            .collect();
        Self {
            words,
            times,
            same,
            heard: is_heard,
            extra,
            gone,
            disputed,
            echo,
            follows,
            separate,
        }
    }

    fn unname_unclear_words<'a>(
        &self,
        next: &[Speech<'_>],
        heard: &Timeline,
        names: &[Name],
        carried: &mut [Option<Carried<'a>>],
    ) -> Vec<(usize, Carried<'a>)> {
        let mut clear = Vec::new();
        for (index, old) in self.same.iter().enumerate() {
            let word = &next[index];
            let Some(old) = old.map(|old| &self.words[old]) else {
                let around = || {
                    self.times
                        .over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
                        .map(|(other, _)| (&self.words[other], self.echo[other]))
                };
                let repeated = around().any(|(other, _)| other.text == word.text);
                let could_be = |other: &Old, echo: bool| {
                    let theirs = (other.start, other.end);
                    if repeated {
                        return other.text == word.text;
                    }
                    !echo
                        && at_once((word.start, word.end), theirs)
                        && !heard.over(other.start, other.end).any(|(at, _)| {
                            next[at].text == other.text
                                && self.same[at].is_none()
                                && at_once((next[at].start, next[at].end), theirs)
                        })
                };
                carried[index].take_if(|name| {
                    word.usable
                        && around().any(|(other, echo)| {
                            could_be(other, echo)
                                && other
                                    .owner
                                    .is_none_or(|owner| names[owner].human_id != name.human_id)
                                && unheard(other, word, next, heard, &self.separate)
                        })
                });
                continue;
            };
            let Some(owner) = old.owner else {
                continue;
            };
            let said = (old.start, old.end);
            if !word.usable || !at_once((word.start, word.end), said) {
                continue;
            }
            let exact = heard
                .over(old.start, old.end)
                .map(|(at, _)| at)
                .filter(|at| next[*at].text == old.text)
                .filter(|at| (next[*at].start, next[*at].end) == said);
            let mut only_exact = !old.interpolated && !word.interpolated && exact.eq([index]);
            let mut unclear = None;
            for (at, overlap) in heard.over(word.start, word.end) {
                let copy = &next[at];
                let time = (copy.start, copy.end);
                if self.same[at].is_none()
                    && copy.usable
                    && repeats(copy, old)
                    && substantial(overlap, word.end - word.start, copy.end - copy.start)
                    && at_once(time, said)
                {
                    let spoken_over = |span: (f64, f64)| {
                        self.times.over(span.0, span.1).any(|(other, _)| {
                            let other = &self.words[other];
                            at_once(span, (other.start, other.end))
                                && [word, copy]
                                    .into_iter()
                                    .any(|word| unheard(other, word, next, heard, &self.separate))
                        })
                    };
                    if spoken_over(time) {
                        let same = |name: &mut Carried<'_>| name.human_id == names[owner].human_id;
                        carried[at].take_if(same);
                        unclear = unclear.or(carried[index].take_if(same));
                        only_exact = only_exact && !spoken_over(said);
                    }
                }
            }
            clear.extend(unclear.filter(|_| only_exact).map(|name| (index, name)));
        }
        clear
    }

    fn heard_again(&self, next: &[Speech<'_>], heard: &Timeline) -> Vec<Option<usize>> {
        let mut taken: Vec<_> = self.same.iter().map(Option::is_some).collect();
        let mut again = vec![None; self.words.len()];
        for (index, old) in self.same.iter().enumerate() {
            if let Some(old) = old {
                again[*old] = Some(index);
            }
        }
        for (old, again) in self.words.iter().zip(&mut again) {
            if again.is_none() {
                *again = heard
                    .over(old.start - TEXT_WINDOW_MS, old.end + TEXT_WINDOW_MS)
                    .map(|(index, _)| index)
                    .filter(|index| !taken[*index] && repeats(&next[*index], old))
                    .min_by(|left, right| {
                        apart(&next[*left], old).total_cmp(&apart(&next[*right], old))
                    });
                if let Some(index) = *again {
                    taken[index] = true;
                }
            }
        }
        again
    }
}

struct Piece {
    owner: Option<usize>,
    start: f64,
    end: f64,
}

struct Evidence {
    pieces: Vec<Piece>,
    clear: Option<Option<usize>>,
    crowded: bool,
    unheard: bool,
    other_voices: bool,
}

#[derive(Clone)]
struct Carried<'a> {
    human_id: &'a str,
    single_turn: bool,
}

const SPANS_PER_CHUNK: usize = 128;

struct Timeline {
    spans: Vec<(f64, f64, usize)>,
    reach: Vec<f64>,
}

impl Timeline {
    fn new(spans: impl Iterator<Item = (f64, f64, usize)>) -> Self {
        let mut spans: Vec<_> = spans.collect();
        spans.sort_by(|left, right| left.0.total_cmp(&right.0));
        let reach = spans
            .chunks(SPANS_PER_CHUNK)
            .map(|chunk| {
                chunk
                    .iter()
                    .fold(f64::NEG_INFINITY, |reach, span| reach.max(span.1))
            })
            .collect();
        Self { spans, reach }
    }

    fn over(&self, start: f64, end: f64) -> impl Iterator<Item = (usize, f64)> {
        let last = self.spans.partition_point(|span| span.0 < end);
        self.spans[..last]
            .chunks(SPANS_PER_CHUNK)
            .zip(&self.reach)
            .filter(move |(_, reach)| **reach > start)
            .flat_map(|(chunk, _)| chunk)
            .filter(move |span| span.1 > start)
            .map(move |span| (span.2, end.min(span.1) - start.max(span.0)))
    }
}

fn lose(unmatched: &mut Vec<String>, human_id: &str) {
    if !unmatched.iter().any(|known| known == human_id) {
        unmatched.push(human_id.to_owned());
    }
}

fn compatible(left: i64, right: i64) -> bool {
    left == right || left == MIXED_CHANNEL || right == MIXED_CHANNEL
}

fn covered(parts: impl Iterator<Item = (f64, f64)>, start: f64, end: f64) -> f64 {
    let mut until = start;
    parts
        .map(|(from, to)| {
            let added = (to.min(end) - from.max(until)).max(0.0);
            until = until.max(to);
            added
        })
        .sum()
}

fn at_once(left: (f64, f64), right: (f64, f64)) -> bool {
    substantial(
        left.1.min(right.1) - left.0.max(right.0),
        left.1 - left.0,
        right.1 - right.0,
    )
}

fn unheard(
    other: &Old,
    word: &Speech<'_>,
    next: &[Speech<'_>],
    heard: &Timeline,
    separate: &[bool; 3],
) -> bool {
    let theirs = (other.start, other.end);
    other.channel != MIXED_CHANNEL
        && !separate[other.channel as usize]
        && !compatible(word.channel, other.channel)
        && !heard.over(other.start, other.end).any(|(index, _)| {
            let near = &next[index];
            near.text != word.text
                && compatible(near.channel, other.channel)
                && at_once((near.start, near.end), theirs)
        })
}

fn repeats(word: &Speech<'_>, old: &Old) -> bool {
    !word.text.is_empty() && word.text == old.text && compatible(word.channel, old.channel)
}

fn apart(word: &Speech<'_>, old: &Old) -> f64 {
    (word.start - old.start).abs() + (word.end - old.end).abs()
}

fn substantial(overlap: f64, left: f64, right: f64) -> bool {
    overlap > (1.0 - MIN_REFINED_ASSIGNMENT_COVERAGE_RATIO) * left.min(right)
}

fn read_speech<'a>(
    words: &'a [StoredTranscriptWord],
    hints: &[StoredSpeakerHint],
) -> Vec<Speech<'a>> {
    let providers: HashMap<&str, Value> = hints
        .iter()
        .filter(|hint| hint.hint_type == "provider_speaker_index")
        .filter_map(|hint| {
            Some((
                hint.word_id.as_deref()?,
                parse_hint_value_for_render(&hint.value)?,
            ))
        })
        .collect();
    words
        .iter()
        .filter(|word| {
            word.text
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
        })
        .map(|word| {
            let provider = providers.get(word.id.as_str());
            let channel = profile(word.channel.unwrap_or(0.0));
            let provider_channel = provider
                .and_then(|value| value["channel"].as_f64())
                .map(profile);
            let start = word.start_ms.unwrap_or(f64::NAN);
            let end = word.end_ms.unwrap_or(f64::NAN);
            let metadata = word
                .metadata
                .as_ref()
                .and_then(parse_hint_value_for_render)
                .unwrap_or_default();
            let source = metadata["timing"]["source"].as_str();
            let timed = start.is_finite() && end.is_finite() && end >= start;
            Speech {
                id: &word.id,
                text: normalize_source_channel_text(word.text.as_deref().unwrap_or_default()),
                start,
                end: end.max(start + 1.0),
                channel,
                provider_channel,
                speaker: provider.and_then(|value| value["speaker_index"].as_i64()),
                interpolated: source == Some("provider_segment_interpolated"),
                restored: metadata["source_channel_restored"] == true,
                timed,
                usable: timed
                    && source != Some("synthetic_text")
                    && provider_channel.is_none_or(|provider| provider == channel),
            }
        })
        .collect()
}

fn profile(channel: f64) -> i64 {
    match channel {
        0.0 => 0,
        1.0 => 1,
        _ => MIXED_CHANNEL,
    }
}

fn read_assignments(hints: &[StoredSpeakerHint], words: &[Speech<'_>]) -> (Vec<Assignment>, bool) {
    let anchors: HashMap<&str, &Speech<'_>> = words.iter().map(|word| (word.id, word)).collect();
    let mut assignments = Vec::new();
    let mut unreadable = false;
    for (kind, manual) in [
        ("automatic_speaker_assignment", false),
        ("user_speaker_assignment", true),
    ] {
        for hint in hints.iter().filter(|hint| hint.hint_type == kind) {
            let value = parse_hint_value_for_render(&hint.value);
            let Some((value, human_id)) = value
                .as_ref()
                .and_then(|value| Some((value, value["human_id"].as_str()?.to_owned())))
            else {
                unreadable |= manual;
                continue;
            };
            let anchor = hint.word_id.as_deref().and_then(|id| anchors.get(id));
            if human_id.trim().is_empty() {
                continue;
            }
            match read_scope(value, anchor.copied()) {
                Some(scope) => assignments.push(Assignment {
                    human_id,
                    scope,
                    manual,
                }),
                None => unreadable |= manual && value["scope"] == "segment",
            }
        }
    }
    (assignments, unreadable)
}

fn read_scope(value: &Value, anchor: Option<&Speech<'_>>) -> Option<IdentityScope> {
    if value["scope"] == "segment" {
        return serde_json::from_value(value["word_ids"].clone())
            .ok()
            .map(|word_ids| IdentityScope::Words { word_ids });
    }
    if value["scope"].is_object()
        && let Ok(scope) = serde_json::from_value(value["scope"].clone())
    {
        return Some(scope);
    }
    let channel = value["channel"]
        .as_i64()
        .or_else(|| anchor.map(|word| word.channel))?;
    let speaker = value["speaker_index"].as_i64().or_else(|| {
        (!value["channel"].is_number())
            .then(|| anchor.and_then(|word| word.speaker))
            .flatten()
    });
    let channel = (channel as i32).into();
    Some(match speaker {
        Some(speaker) => IdentityScope::ChannelSpeaker {
            channel,
            speaker_index: speaker as i32,
        },
        None => IdentityScope::Channel { channel },
    })
}

fn manual_owners(assignments: &[Assignment], words: &[Speech<'_>]) -> Vec<Option<usize>> {
    let mut by_word = HashMap::new();
    let mut by_speaker = HashMap::new();
    let mut by_channel = HashMap::new();
    for (index, assignment) in assignments.iter().enumerate() {
        match &assignment.scope {
            IdentityScope::Words { word_ids } => {
                by_word.extend(word_ids.iter().map(|id| (id.as_str(), index)));
            }
            IdentityScope::ChannelSpeaker {
                channel,
                speaker_index,
            } => {
                by_speaker.insert((*channel as i64, i64::from(*speaker_index)), index);
            }
            IdentityScope::Channel { channel } => {
                by_channel.insert(*channel as i64, index);
            }
        }
    }
    words
        .iter()
        .map(|word| {
            by_word
                .get(word.id)
                .or_else(|| by_speaker.get(&(word.channel, word.speaker?)))
                .or_else(|| by_channel.get(&word.channel))
                .copied()
                .filter(|index| assignments[*index].manual)
        })
        .collect()
}

fn same_audio<'a>(
    previous: impl Iterator<Item = &'a Speech<'a>>,
    next: &[Speech<'_>],
    heard: &Timeline,
    comparable: impl Fn(i64, i64) -> bool,
) -> bool {
    let mut total = 0;
    let mut agreed = 0;
    for word in previous.filter(|word| word.usable) {
        let length = word.text.chars().count();
        total += length;
        let nearby: String = heard
            .over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
            .map(|(index, _)| &next[index])
            .filter(|other| comparable(word.channel, other.channel))
            .map(|other| other.text.as_str())
            .collect();
        if nearby.contains(&word.text) {
            agreed += length;
        }
    }
    total > 0 && agreed as f64 >= total as f64 * MIN_TEXT_AGREEMENT_RATIO
}

fn fits_later(previous: &[Speech<'_>], next: &[Speech<'_>], heard: &Timeline, lone: bool) -> bool {
    let mut spoken = in_time_order(previous);
    spoken.sort_by(|left, right| left.text.cmp(&right.text));
    let end = spoken.iter().fold(0.0, |end: f64, word| end.max(word.end));
    let mut later: HashMap<&str, Vec<&Speech<'_>>> = HashMap::new();
    for word in next.iter().filter(|word| word.timed && word.start >= end) {
        later.entry(&word.text).or_default().push(word);
    }
    for words in later.values_mut() {
        words.sort_by(|left, right| by_time(left, right));
    }
    let (mut here, mut total) = (0, 0);
    let mut matched = HashSet::new();
    let mut there: HashMap<i64, (usize, usize, [usize; 3], usize)> = HashMap::new();
    let mut group = 0;
    let channels: HashSet<i64> = (next.iter().filter(|word| word.timed))
        .map(|word| word.channel)
        .collect();
    for (index, word) in spoken.iter().enumerate() {
        if spoken[group].text != word.text {
            group = index;
        }
        let length = word.text.chars().count();
        if channels
            .iter()
            .any(|channel| compatible(word.channel, *channel))
        {
            total += length;
        }
        let again =
            |other: &Speech<'_>| other.text == word.text && compatible(word.channel, other.channel);
        let found = heard
            .over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
            .map(|(at, _)| at)
            .find(|at| again(&next[*at]) && !matched.contains(at));
        if let Some(at) = found {
            matched.insert(at);
            here += length;
        }
        for (at, other) in later
            .get(word.text.as_str())
            .into_iter()
            .flatten()
            .enumerate()
        {
            let shift = other.start - word.start;
            if shift < end || !again(other) {
                continue;
            }
            let place = (shift / TEXT_WINDOW_MS) as i64;
            for place in [place, place.saturating_add(1)] {
                let (last, text, until, agreed) =
                    there.entry(place).or_insert((usize::MAX, group, [0; 3], 0));
                if *text != group {
                    (*text, *until) = (group, [0; 3]);
                }
                let until = &mut until[other.channel as usize];
                if *last != index && (lone || at >= *until) {
                    (*last, *until) = (index, at + 1);
                    *agreed += length;
                }
            }
        }
    }
    there.values().any(|(_, _, _, agreed)| {
        *agreed >= here && *agreed as f64 >= total as f64 * MIN_TEXT_AGREEMENT_RATIO
    })
}

fn in_time_order<'a, 'b>(words: &'b [Speech<'a>]) -> Vec<&'b Speech<'a>> {
    let mut words: Vec<_> = words
        .iter()
        .filter(|word| word.usable && !word.text.is_empty())
        .collect();
    words.sort_by(|left, right| by_time(left, right));
    words
}

fn by_time(left: &Speech<'_>, right: &Speech<'_>) -> std::cmp::Ordering {
    (left.start.total_cmp(&right.start))
        .then(left.end.total_cmp(&right.end))
        .then(left.channel.cmp(&right.channel))
}

fn rests_on_one_word(previous: &[Speech<'_>], next: &[Speech<'_>], heard: &Timeline) -> bool {
    let fragment = in_time_order(previous);
    if fragment.len() > MAX_FRAGMENT_WORDS {
        return false;
    }
    let end = fragment
        .iter()
        .fold(0.0, |end: f64, word| end.max(word.end));
    let after = next
        .iter()
        .filter(|word| word.timed && !word.text.is_empty() && word.start >= end)
        .count();
    let matches: Vec<_> = fragment
        .iter()
        .filter_map(|word| {
            let starts = || {
                heard
                    .over(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
                    .map(|(index, _)| &next[index])
                    .filter(|other| {
                        other.text == word.text && compatible(word.channel, other.channel)
                    })
                    .map(|other| other.start)
            };
            Some((
                word,
                starts().min_by(f64::total_cmp)?,
                starts().max_by(f64::total_cmp)?,
            ))
        })
        .collect();
    let two = matches.iter().enumerate().any(|(at, (left, first, _))| {
        matches[at + 1..].iter().any(|(right, _, last)| {
            left.text != right.text && (left.end > right.start || first < last)
        })
    });
    after > fragment.len() && !two
}

fn in_channel_order<'a>(words: &'a [Speech<'_>]) -> Vec<(usize, &'a Speech<'a>)> {
    let mut order: Vec<_> = words
        .iter()
        .enumerate()
        .filter(|(_, word)| word.usable)
        .collect();
    order.sort_by(|(_, left), (_, right)| {
        left.channel
            .cmp(&right.channel)
            .then_with(|| left.start.total_cmp(&right.start))
    });
    order
}

fn old_turns(
    words: &[Speech<'_>],
    named: &[Option<usize>],
    owners: &[Option<usize>],
    first_name: usize,
) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut last = None;
    for (index, word) in in_channel_order(words) {
        let owner = owners[index].map(|owner| owner + first_name);
        match turns.last_mut() {
            Some(turn)
                if turn.channel == word.channel
                    && last == named[index]
                    && turn.owner == owner
                    && turn.speaker == word.speaker
                    && word.start - turn.end <= MAX_PAUSE_MS =>
            {
                turn.end = turn.end.max(word.end);
            }
            _ => turns.push(Turn {
                start: word.start,
                end: word.end,
                channel: word.channel,
                speaker: word.speaker,
                owner,
            }),
        }
        last = named[index];
    }
    turns
}

fn old_words(
    words: Vec<Speech<'_>>,
    owners: &[Option<usize>],
    first_name: usize,
) -> impl Iterator<Item = Old> {
    words
        .into_iter()
        .zip(owners)
        .filter(|(word, _)| word.usable)
        .map(move |(word, owner)| Old {
            text: word.text,
            start: word.start,
            end: word.end,
            channel: word.channel,
            interpolated: word.interpolated,
            owner: owner.map(|owner| owner + first_name),
        })
}

fn gather(
    index: usize,
    next: &[Speech<'_>],
    heard: &Timeline,
    turns: &[Turn],
    spoken: &Timeline,
    known: &Known,
    names: &[Name],
) -> Evidence {
    let word = &next[index];
    let mut evidence = Evidence {
        pieces: Vec::new(),
        clear: None,
        crowded: false,
        unheard: false,
        other_voices: false,
    };
    if !word.timed {
        return evidence;
    }
    let length = word.end - word.start;
    let mut crosses_layout = false;
    for (turn, overlap) in spoken.over(word.start, word.end) {
        let turn = &turns[turn];
        if (word.usable && !compatible(word.channel, turn.channel))
            || !substantial(overlap, length, turn.end - turn.start)
        {
            continue;
        }
        crosses_layout |= word.channel != turn.channel;
        evidence.other_voices |= word.channel != turn.channel
            || turn.speaker.is_some()
            || turn.owner.is_some_and(|owner| names[owner].single_turn);
        evidence.pieces.push(Piece {
            owner: turn.owner,
            start: word.start.max(turn.start),
            end: word.end.min(turn.end),
        });
    }
    let human = |piece: &Piece| piece.owner.map(|owner| names[owner].human_id.as_str());
    let beside = |old: usize| Piece {
        owner: known.words[old].owner,
        start: word.start,
        end: word.start,
    };
    evidence.unheard = word.usable && !known.heard[index];
    let gone = |start: f64, end: f64| {
        known
            .times
            .over(start, end)
            .map(|(old, _)| old)
            .filter(|old| known.gone[*old] && compatible(word.channel, known.words[*old].channel))
    };
    if evidence.unheard {
        evidence.pieces = gone(word.start, word.end)
            .chain(known.same[index])
            .map(beside)
            .collect();
    } else {
        let missing = gone(word.start - TEXT_WINDOW_MS, word.end + TEXT_WINDOW_MS)
            .filter(|_| known.extra[index]);
        for piece in missing.chain(known.same[index]).map(beside) {
            if !evidence
                .pieces
                .iter()
                .any(|other| human(other) == human(&piece))
            {
                evidence.pieces.push(piece);
            }
        }
    }
    evidence.crowded = known.disputed[index]
        || evidence.pieces.iter().enumerate().any(|(at, left)| {
            evidence.pieces[at + 1..].iter().any(|right| {
                human(left) != human(right)
                    && substantial(
                        left.end.min(right.end) - left.start.max(right.start),
                        left.end - left.start,
                        right.end - right.start,
                    )
            })
        })
        || heard.over(word.start, word.end).any(|(at, overlap)| {
            let other = &next[at];
            let rival = if other.channel == word.channel {
                other.speaker != word.speaker
            } else {
                crosses_layout || compatible(word.channel, other.channel)
            };
            at != index && rival && substantial(overlap, length, other.end - other.start)
        });
    if let Some(first) = evidence.pieces.first()
        && word.usable
        && !evidence.crowded
        && !evidence.unheard
        && evidence
            .pieces
            .iter()
            .all(|piece| human(piece) == human(first))
    {
        let parts = evidence.pieces.iter().map(|piece| (piece.start, piece.end));
        if covered(parts, word.start, word.end) >= length * MIN_REFINED_ASSIGNMENT_COVERAGE_RATIO {
            let single = evidence
                .pieces
                .iter()
                .find(|piece| piece.owner.is_some_and(|owner| names[owner].single_turn));
            evidence.clear = Some(single.unwrap_or(first).owner);
        }
    }
    evidence
}

fn resolve<'a>(
    next: &[Speech<'_>],
    evidence: &[Evidence],
    names: &'a [Name],
) -> Vec<Option<Carried<'a>>> {
    let mut carried = vec![None; next.len()];
    let mut voices: HashMap<(i64, i64), Option<Option<&str>>> = HashMap::new();
    for (word, evidence) in next.iter().zip(evidence.iter()) {
        let Some(speaker) = word.speaker.filter(|_| !evidence.unheard) else {
            continue;
        };
        for piece in &evidence.pieces {
            let human = piece.owner.map(|owner| names[owner].human_id.as_str());
            voices
                .entry((word.channel, speaker))
                .and_modify(|known| {
                    if *known != Some(human) {
                        *known = None;
                    }
                })
                .or_insert(Some(human));
        }
    }
    let one_person = |word: &Speech<'_>| {
        word.speaker.is_some_and(|speaker| {
            voices
                .get(&(word.channel, speaker))
                .is_some_and(Option::is_some)
        })
    };
    let order = in_channel_order(next);
    let mut end = f64::NEG_INFINITY;
    let turns = order.chunk_by(|(_, left), (_, right)| {
        end = end.max(left.end);
        let together = left.channel == right.channel
            && left.speaker == right.speaker
            && right.start - end <= MAX_PAUSE_MS;
        if !together {
            end = f64::NEG_INFINITY;
        }
        together
    });
    for turn in turns {
        let clear: Vec<Option<&Name>> = turn
            .iter()
            .filter_map(|(index, _)| evidence[*index].clear)
            .map(|owner| owner.map(|owner| &names[owner]))
            .collect();
        let Some(first) = clear.first() else {
            continue;
        };
        let human = |name: &Option<&'a Name>| name.map(|name| name.human_id.as_str());
        if clear.iter().any(|name| human(name) != human(first)) {
            for (index, word) in turn {
                if let Some(Some(owner)) = evidence[*index].clear
                    && !word.interpolated
                {
                    carried[*index] = Some(Carried {
                        human_id: &names[owner].human_id,
                        single_turn: names[owner].single_turn,
                    });
                }
            }
            continue;
        }
        let Some(human_id) = human(first) else {
            continue;
        };
        let single_turn = clear.iter().flatten().any(|name| name.single_turn);
        let says = |piece: &Piece| {
            piece
                .owner
                .is_some_and(|owner| names[owner].human_id == human_id)
        };
        let alone = turn
            .iter()
            .all(|(index, _)| evidence[*index].pieces.iter().all(says));
        for (index, word) in turn {
            let evidence = &evidence[*index];
            let belongs = evidence.clear.is_some()
                || (!evidence.crowded
                    && !evidence.unheard
                    && !evidence.pieces.is_empty()
                    && evidence.pieces.iter().all(says)
                    && (one_person(word)
                        || (word.speaker.is_none() && alone && !evidence.other_voices)));
            if belongs {
                carried[*index] = Some(Carried {
                    human_id,
                    single_turn,
                });
            }
        }
    }
    carried
}

fn write_hints(next: &[Speech<'_>], carried: &[Option<Carried<'_>>]) -> Vec<StoredSpeakerHint> {
    let mut voices: BTreeMap<(i64, Option<i64>), Option<&str>> = BTreeMap::new();
    let mut numbered = HashSet::new();
    for (word, name) in next.iter().zip(carried) {
        if word.speaker.is_some() {
            numbered.insert(word.channel);
            numbered.extend(word.provider_channel);
        }
        let name = name
            .as_ref()
            .filter(|name| !name.single_turn)
            .map(|name| name.human_id);
        for channel in [Some(word.channel), word.provider_channel]
            .into_iter()
            .flatten()
        {
            voices
                .entry((channel, word.speaker))
                .and_modify(|known| {
                    if *known != name {
                        *known = None;
                    }
                })
                .or_insert(name);
        }
    }
    let unnamed_microphone = voices.get(&(MIC_CHANNEL, None)) == Some(&None);
    voices.retain(|(channel, speaker), name| {
        name.is_some()
            && match speaker {
                Some(_) => *channel != MIC_CHANNEL || !unnamed_microphone,
                None => !numbered.contains(channel),
            }
    });

    let mut hints = Vec::new();
    let mut segments: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut written = HashSet::new();
    for (word, name) in next.iter().zip(carried) {
        let Some(name) = name else {
            continue;
        };
        let voice = (word.channel, word.speaker);
        if voices.contains_key(&voice) {
            if written.insert(voice) {
                hints.push(manual_hint(
                    word.id,
                    "",
                    serde_json::json!({
                        "human_id": name.human_id,
                        "scope": "speaker",
                        "channel": word.channel,
                        "speaker_index": word.speaker,
                    }),
                ));
            }
            continue;
        }
        match segments
            .iter_mut()
            .find(|(human_id, _)| *human_id == name.human_id)
        {
            Some((_, word_ids)) => word_ids.push(word.id),
            None => segments.push((name.human_id, vec![word.id])),
        }
    }
    hints.extend(segments.into_iter().map(|(human_id, word_ids)| {
        manual_hint(
            word_ids[0],
            ":segment",
            serde_json::json!({
                "human_id": human_id,
                "scope": "segment",
                "word_ids": word_ids,
                "extend_to_adjacent": false,
            }),
        )
    }));
    hints
}

fn manual_hint(word_id: &str, suffix: &str, value: Value) -> StoredSpeakerHint {
    StoredSpeakerHint {
        id: format!("{word_id}:user_speaker_assignment{suffix}"),
        word_id: Some(word_id.to_owned()),
        hint_type: "user_speaker_assignment".into(),
        value: Value::String(value.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type Said = (&'static str, i64, i64, i64, Option<i64>);

    const MIC: i64 = 0;
    const REMOTE: i64 = 1;
    const MIXED: i64 = 2;

    fn transcript(prefix: &str, said: &[Said]) -> BatchRefinementSource {
        let mut words = Vec::new();
        let mut speaker_hints = Vec::new();
        for (index, (text, start, end, channel, speaker)) in said.iter().enumerate() {
            let id = format!("{prefix}{index}");
            if let Some(speaker) = speaker {
                speaker_hints.push(StoredSpeakerHint {
                    id: format!("{id}:provider_speaker_index"),
                    word_id: Some(id.clone()),
                    hint_type: "provider_speaker_index".into(),
                    value: json!({"channel": channel, "speaker_index": speaker}),
                });
            }
            words.push(StoredTranscriptWord {
                id,
                text: Some((*text).into()),
                start_ms: Some(*start as f64),
                end_ms: Some(*end as f64),
                channel: Some(*channel as f64),
                speaker: None,
                metadata: None,
            });
        }
        BatchRefinementSource {
            id: prefix.into(),
            started_at: 0.0,
            words,
            speaker_hints,
        }
    }

    fn named(mut source: BatchRefinementSource, names: &[Value]) -> BatchRefinementSource {
        for (index, value) in names.iter().enumerate() {
            source.speaker_hints.push(StoredSpeakerHint {
                id: format!("name{index}"),
                word_id: Some(source.words[0].id.clone()),
                hint_type: "user_speaker_assignment".into(),
                value: Value::String(value.to_string()),
            });
        }
        source
    }

    fn voice(human_id: &str, channel: i64, speaker: Option<i64>) -> Value {
        json!({"human_id": human_id, "scope": "speaker", "channel": channel, "speaker_index": speaker})
    }

    fn turn(human_id: &str, word_ids: &[&str]) -> Value {
        json!({"human_id": human_id, "scope": "segment", "word_ids": word_ids})
    }

    fn carry(
        sources: &[BatchRefinementSource],
        next: &BatchRefinementSource,
    ) -> (String, Vec<String>, CarriedNames) {
        let result = carry_manual_names(sources, &next.words, &next.speaker_hints);
        let mut hints = next.speaker_hints.clone();
        hints.extend(result.hints.iter().cloned());
        let shown = crate::render_input_from_stored(Some(0), &next.words, &hints).unwrap();
        let words = shown
            .words
            .iter()
            .map(|word| crate::FinalizedWord {
                id: word.id.clone(),
                text: word.text.clone(),
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                channel: word.channel,
                state: crate::WordState::Final,
                speaker_index: word.speaker_index,
            })
            .collect::<Vec<_>>();
        let options = crate::segment_options_for_assignments(&shown.assignments);
        let mut names: Vec<(String, String)> =
            crate::build_segments(&words, &[], &shown.assignments, Some(&options))
                .into_iter()
                .flat_map(|segment| {
                    let name = segment.key.speaker_human_id.unwrap_or_else(|| "-".into());
                    segment
                        .words
                        .into_iter()
                        .map(move |word| (word.id.unwrap(), name.clone()))
                })
                .collect();
        names.sort_by_key(|(id, _)| id[1..].parse::<usize>().unwrap());
        let shown = names
            .into_iter()
            .map(|(_, name)| name)
            .collect::<Vec<_>>()
            .join(" ");
        (shown, result.unmatched_human_ids.clone(), result)
    }

    const TALK: [Said; 4] = [
        ("hello", 0, 400, REMOTE, Some(0)),
        ("there", 400, 900, REMOTE, Some(0)),
        ("good", 1_500, 1_900, REMOTE, Some(1)),
        ("morning", 1_900, 2_600, REMOTE, Some(1)),
    ];

    fn both_named() -> BatchRefinementSource {
        named(
            transcript("o", &TALK),
            &[voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))],
        )
    }

    #[test]
    fn names_follow_the_speech_when_a_provider_swaps_splits_or_merges_its_speaker_numbers() {
        for (numbers, voices) in [
            ([0, 0, 1, 1], 2),
            ([1, 1, 0, 0], 2),
            ([4, 5, 7, 7], 3),
            ([3, 3, 3, 3], 0),
        ] {
            let mut said = TALK;
            for (word, number) in said.iter_mut().zip(numbers) {
                word.4 = Some(number);
                word.1 += 60;
                word.2 += 60;
            }
            let (shown, unmatched, result) = carry(&[both_named()], &transcript("n", &said));
            assert_eq!(shown, "ana ana ben ben", "{numbers:?}");
            assert!(unmatched.is_empty(), "{numbers:?}");
            let wide = result
                .hints
                .iter()
                .filter(|hint| {
                    hint.value
                        .as_str()
                        .unwrap()
                        .contains(r#""scope":"speaker""#)
                })
                .count();
            assert_eq!(wide, voices, "{numbers:?}");
        }
    }

    #[test]
    fn a_name_set_on_one_turn_stays_on_that_turn() {
        let mut said = TALK.to_vec();
        said.push(("again", 4_000, 4_600, REMOTE, Some(0)));
        let old = named(transcript("o", &said), &[turn("ana", &["o0", "o1"])]);
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &said));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana - - -", 0));

        let old = named(
            transcript("o", &said),
            &[voice("ana", REMOTE, Some(0)), turn("cy", &["o4"])],
        );
        let (shown, unmatched, _) = carry(std::slice::from_ref(&old), &transcript("n", &said));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana - - cy", 0));

        let (shown, unmatched, _) = carry(&[old], &transcript("n", &said[..4]));
        assert_eq!(shown, "ana ana - -");
        assert_eq!(unmatched, ["cy"]);
    }

    #[test]
    fn overlapping_speech_and_speech_the_first_transcript_missed_stay_unnamed() {
        let mut said = TALK.to_vec();
        said.extend([
            ("both", 5_000, 5_600, REMOTE, Some(0)),
            ("talking", 5_000, 5_600, REMOTE, Some(1)),
        ]);
        let old = named(
            transcript("o", &said),
            &[voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))],
        );
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &said));
        assert_eq!(shown, "ana ana ben ben - -");
        assert_eq!(unmatched, ["ana", "ben"]);

        let mut said = TALK.to_vec();
        said.push(("sorry", 0, 400, REMOTE, Some(2)));
        let (shown, unmatched, _) = carry(&[both_named()], &transcript("n", &said));
        assert_eq!(shown, "- ana ben ben -");
        assert_eq!(unmatched, ["ana"]);

        let mut said = TALK.to_vec();
        said.push(("missed", 9_000, 9_600, REMOTE, Some(0)));
        let (shown, unmatched, _) = carry(&[both_named()], &transcript("n", &said));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana ben ben -", 0));
    }

    #[test]
    fn microphone_and_remote_names_never_trade_places() {
        let said = [
            ("mine", 0, 600, MIC, None),
            ("theirs", 0, 600, REMOTE, Some(0)),
            ("mine", 1_000, 1_600, MIC, None),
            ("later", 2_000, 2_600, REMOTE, Some(0)),
        ];
        let names = [voice("me", MIC, None), voice("ana", REMOTE, Some(0))];
        let old = named(transcript("o", &said), &names);
        let (shown, unmatched, _) = carry(std::slice::from_ref(&old), &transcript("n", &said));
        assert_eq!((shown.as_str(), unmatched.len()), ("me ana me ana", 0));

        let mixed = said.map(|(text, start, end, _, _)| (text, start, end, MIXED, Some(0)));
        let (shown, unmatched, _) = carry(std::slice::from_ref(&old), &transcript("n", &mixed));
        assert_eq!(shown, "- - me ana");
        assert_eq!(unmatched, ["me", "ana"]);

        let old = named(
            transcript("o", &mixed[2..]),
            &[voice("ana", MIXED, Some(0))],
        );
        let echoed = [
            ("mine", 1_000, 1_600, MIC, None),
            ("mine", 1_000, 1_600, REMOTE, Some(0)),
            ("later", 2_000, 2_600, REMOTE, Some(0)),
        ];
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &echoed));
        assert_eq!(shown, "- - ana");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn speech_that_cannot_be_placed_keeps_no_name_and_is_reported() {
        let next = transcript("n", &TALK);

        let mut disputed = next.clone();
        disputed.speaker_hints[0].value = json!({"channel": MIC, "speaker_index": 0});
        let (_, unmatched, _) = carry(&[both_named()], &disputed);
        assert_eq!(unmatched, ["ana"]);

        let mut invented = next.clone();
        for word in &mut invented.words {
            word.metadata = Some(json!({"timing": {"source": "synthetic_text"}}));
        }
        let (shown, unmatched, _) = carry(&[both_named()], &invented);
        assert_eq!(shown, "- - - -");
        assert_eq!(unmatched, ["ana", "ben"]);

        let mut unreadable = both_named();
        unreadable.speaker_hints.last_mut().unwrap().value = json!("{");
        let (shown, unmatched, _) = carry(&[unreadable], &next);
        assert_eq!(shown, "ana ana - -");
        assert_eq!(unmatched, [""]);

        for word_ids in [json!(null), json!(["o0", 7])] {
            let hint = json!({"human_id": "ana", "scope": "segment", "word_ids": word_ids});
            let damaged = named(transcript("o", &TALK), &[hint]);
            let (_, unmatched, _) = carry(&[damaged], &next);
            assert_eq!(unmatched, [""], "{word_ids}");
        }

        let mut inferred = both_named();
        for hint in &mut inferred.speaker_hints {
            if hint.hint_type == "user_speaker_assignment" {
                hint.hint_type = "automatic_speaker_assignment".into();
            }
        }
        let (_, unmatched, result) = carry(&[inferred], &next);
        assert_eq!((unmatched.len(), result.hints.len()), (0, 0));
    }

    #[test]
    fn a_word_another_voice_mostly_said_is_never_given_to_the_voice_it_was_merged_into() {
        let said = [
            ("hello", 0, 3_000, REMOTE, Some(0)),
            ("okay", 3_000, 3_500, REMOTE, Some(1)),
        ];
        let merged = [
            ("hello", 0, 2_850, REMOTE, Some(0)),
            ("okay", 2_850, 3_500, REMOTE, Some(0)),
            ("missed", 3_600, 3_900, REMOTE, Some(0)),
        ];
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        for (names, lost) in [(&names[..1], vec!["ana"]), (&names[..], vec!["ana", "ben"])] {
            let old = named(transcript("o", &said), names);
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &merged));
            assert_eq!(shown, "ana - -");
            assert_eq!(unmatched, lost);
        }
    }

    #[test]
    fn a_word_that_spans_two_people_is_never_given_to_either() {
        let said = [
            ("hello", 0, 1_000, REMOTE, Some(0)),
            ("okay", 1_000, 1_400, REMOTE, Some(1)),
            ("good", 1_500, 1_900, REMOTE, Some(1)),
        ];
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        for start in [850, 550] {
            let mut next = said;
            next[0].2 = start;
            next[1].1 = start;
            next[1].4 = Some(0);
            let old = named(transcript("o", &said), &names);
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(shown, "ana - ben", "{start}");
            assert_eq!(unmatched, ["ana", "ben"], "{start}");
        }
    }

    #[test]
    fn speech_over_a_named_person_on_a_partly_restored_channel_stays_unnamed() {
        let said = [
            ("hello", 0, 600, MIC, None),
            ("yeah", 2_000, 2_600, REMOTE, Some(0)),
            ("bye", 4_000, 4_600, MIC, None),
        ];
        let old = named(
            transcript("o", &said),
            &[voice("me", MIC, None), voice("ana", REMOTE, Some(0))],
        );
        let next = [
            ("hello", 0, 600, MIC, Some(0)),
            ("overlap", 0, 600, MIXED, Some(1)),
            ("yeah", 2_000, 2_600, MIXED, Some(1)),
            ("bye", 4_000, 4_600, MIC, Some(0)),
        ];
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "- - ana me");
        assert_eq!(unmatched, ["me"]);
    }

    #[test]
    fn a_word_that_mostly_follows_a_named_person_stays_unnamed_whatever_its_number() {
        let said = [
            ("hello", 0, 400, REMOTE, Some(0)),
            ("good", 5_000, 5_400, REMOTE, Some(1)),
            ("morning", 5_500, 5_900, REMOTE, Some(1)),
        ];
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        for (ana, ben) in [(Some(0), Some(0)), (None, None), (Some(0), Some(1))] {
            let next = [
                ("hello", 0, 300, REMOTE, ana),
                ("actually", 300, 1_100, REMOTE, ana),
                ("good", 5_000, 5_400, REMOTE, ben),
                ("morning", 5_500, 5_900, REMOTE, ben),
            ];
            let old = named(transcript("o", &said), &names);
            let (names, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(
                (names.as_str(), unmatched.len()),
                ("ana - ben ben", 0),
                "{next:?}"
            );
        }
    }

    #[test]
    fn speech_first_heard_in_a_pause_is_not_given_to_the_person_who_paused() {
        let said = |channel, speaker, wait| {
            [
                ("hello", 0, 400, channel, speaker),
                ("wait", 500, 1_100, channel, wait),
                ("there", 1_200, 1_600, channel, speaker),
            ]
        };
        let paused = |channel, speaker| {
            let [hello, _, there] = said(channel, speaker, None);
            named(
                transcript("o", &[hello, there]),
                &[voice("ana", channel, speaker)],
            )
        };
        let remote = paused(REMOTE, Some(0));
        for next in [
            said(REMOTE, Some(0), Some(1)),
            said(MIXED, Some(0), Some(1)),
            said(REMOTE, Some(0), Some(0)),
            said(REMOTE, None, None),
            said(MIXED, None, None),
        ] {
            let (names, unmatched, _) =
                carry(std::slice::from_ref(&remote), &transcript("n", &next));
            assert_eq!(
                (names.as_str(), unmatched.len()),
                ("ana - ana", 0),
                "{next:?}"
            );
        }
        let next = transcript("n", &said(MIC, None, None));
        let (shown, unmatched, _) = carry(&[paused(MIC, None)], &next);
        assert_eq!((shown.as_str(), unmatched.len()), ("ana - ana", 0));

        let [hello, _, there] = said(MIC, None, None);
        let turn = named(
            transcript("o", &[hello, there]),
            &[turn("ana", &["o0", "o1"])],
        );
        let (shown, unmatched, _) = carry(&[turn], &next);
        assert_eq!((shown.as_str(), unmatched.len()), ("ana - ana", 0));
    }

    #[test]
    fn a_newly_heard_word_outside_the_old_speech_stays_unnamed_even_with_the_same_number() {
        for speaker in [Some(0), None] {
            let old = [
                ("hello", 2_000, 4_000, REMOTE, speaker),
                ("there", 4_000, 6_000, REMOTE, speaker),
            ];
            let next = [
                ("well", 1_500, 1_950, REMOTE, speaker),
                ("hello", 2_000, 4_000, REMOTE, speaker),
                ("there", 4_000, 6_000, REMOTE, speaker),
                ("friend", 6_050, 6_500, REMOTE, speaker),
            ];
            let old = named(transcript("o", &old), &[voice("ana", REMOTE, speaker)]);
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!((shown.as_str(), unmatched.len()), ("- ana ana -", 0));
        }
    }

    #[test]
    fn a_newly_heard_word_over_several_repeated_words_stays_unnamed() {
        let said = [
            ("I", 0, 200, REMOTE, Some(0)),
            ("think", 200, 400, REMOTE, Some(0)),
            ("so", 400, 600, REMOTE, Some(0)),
        ];
        let old = named(transcript("o", &said), &[voice("ana", REMOTE, Some(0))]);
        let mut next = said.to_vec();
        next.push(("yeah", 100, 550, REMOTE, Some(0)));
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana ana -", 0));
    }

    #[test]
    fn touching_a_short_reworded_word_does_not_name_speech_over_a_named_person() {
        let said = [
            ("I", 0, 200, REMOTE, Some(0)),
            ("think", 200, 400, REMOTE, Some(0)),
            ("so", 400, 600, REMOTE, Some(0)),
            ("um", 600, 700, REMOTE, Some(0)),
        ];
        let mut next = said.to_vec();
        next[3].0 = "uh";
        next.push(("yeah", 100, 625, REMOTE, Some(0)));
        let old = named(transcript("o", &said), &[voice("ana", REMOTE, Some(0))]);
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana ana ana -", 0));

        let said = [
            ("good", 0, 500, REMOTE, Some(0)),
            ("point", 500, 950, REMOTE, Some(0)),
            ("um", 950, 1_000, REMOTE, Some(0)),
            ("yes", 1_100, 1_300, REMOTE, Some(1)),
            ("thanks", 5_000, 5_500, REMOTE, Some(1)),
        ];
        let mut next = said;
        next[2].0 = "uh";
        next[3] = ("yep", 700, 965, REMOTE, Some(0));
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        let old = named(transcript("o", &said), &names);
        let (shown, _, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "ana ana ana - ben");
    }

    #[test]
    fn unnumbered_microphone_speech_never_takes_the_name_of_a_numbered_voice() {
        let old = named(
            transcript("o", &[("hello", 0, 500, MIC, Some(0))]),
            &[voice("ana", MIC, Some(0))],
        );
        let next = transcript(
            "n",
            &[
                ("hello", 0, 500, MIC, Some(0)),
                ("missed", 1_000, 1_500, MIC, None),
            ],
        );
        let (_, unmatched, result) = carry(&[old], &next);
        assert!(unmatched.is_empty());
        let mut hints = next.speaker_hints.clone();
        hints.extend(result.hints);
        let shown = crate::render_input_from_stored(Some(0), &next.words, &hints).unwrap();
        let words: Vec<_> = shown
            .words
            .iter()
            .map(|word| crate::FinalizedWord {
                id: word.id.clone(),
                text: word.text.clone(),
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                channel: word.channel,
                state: crate::WordState::Final,
                speaker_index: word.speaker_index,
            })
            .collect();
        let mut options = crate::segment_options_for_assignments(&shown.assignments);
        options.isolated_mic_ranges = Some(vec![(0, 10_000)]);
        let names: Vec<_> = crate::build_segments(&words, &[], &shown.assignments, Some(&options))
            .into_iter()
            .map(|segment| segment.key.speaker_human_id)
            .collect();
        assert_eq!(names, [Some("ana".to_owned()), None]);
    }

    #[test]
    fn a_name_for_a_whole_channel_never_reaches_a_word_whose_channel_is_disputed() {
        let old = named(
            transcript(
                "o",
                &[
                    ("hello", 0, 500, REMOTE, None),
                    ("world", 1_000, 1_500, MIC, None),
                ],
            ),
            &[voice("ana", REMOTE, None)],
        );
        let mut next = transcript(
            "n",
            &[
                ("hello", 0, 500, REMOTE, None),
                ("world", 1_000, 1_500, MIC, Some(0)),
            ],
        );
        next.speaker_hints[0].value = json!({"channel": REMOTE, "speaker_index": 0});
        let (shown, unmatched, _) = carry(&[old], &next);
        assert_eq!((shown.as_str(), unmatched.len()), ("ana -", 0));
    }

    #[test]
    fn a_word_split_into_three_keeps_its_name_without_a_question() {
        let old = [
            ("eighty-one-year", 0, 600, REMOTE, Some(0)),
            ("anniversary", 2_000, 2_600, REMOTE, Some(0)),
            ("celebration", 2_600, 3_200, REMOTE, Some(0)),
        ];
        let next = [
            ("81", 0, 200, REMOTE, Some(0)),
            ("a", 200, 400, REMOTE, Some(0)),
            ("year", 400, 600, REMOTE, Some(0)),
            ("um", 580, 900, REMOTE, Some(0)),
            old[1],
            old[2],
        ];
        let old = named(transcript("o", &old), &[voice("ana", REMOTE, Some(0))]);
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(
            (shown.as_str(), unmatched.len()),
            ("ana ana ana - ana ana", 0)
        );
    }

    #[test]
    fn a_named_word_that_moved_or_was_heard_differently_keeps_its_name_or_is_reported() {
        let said = [
            ("I", 0, 200, REMOTE, Some(0)),
            ("really", 200, 700, REMOTE, Some(0)),
            ("think", 1_300, 1_700, REMOTE, Some(0)),
        ];
        let old = named(transcript("o", &said), &[voice("ana", REMOTE, Some(0))]);
        for (second, shown, lost) in [
            (("really", 280, 780, REMOTE, Some(3)), "ana ana ana", 0),
            (("surely", 260, 760, REMOTE, Some(3)), "ana ana ana", 0),
            (("really", 710, 1_200, REMOTE, Some(0)), "ana - ana", 1),
            (("surely", 620, 1_200, REMOTE, Some(0)), "ana - ana", 1),
            (("surely", 710, 1_200, REMOTE, Some(0)), "ana - ana", 0),
        ] {
            let next = [said[0], second, said[2]];
            let (names, unmatched, _) = carry(std::slice::from_ref(&old), &transcript("n", &next));
            assert_eq!((names.as_str(), unmatched.len()), (shown, lost), "{next:?}");
        }
    }

    #[test]
    fn a_word_another_person_said_nearby_is_not_taken_by_the_person_it_moved_into() {
        let said = [
            ("good", 0, 500, REMOTE, Some(0)),
            ("point", 500, 1_000, REMOTE, Some(0)),
            ("yes", 1_100, 1_300, REMOTE, Some(1)),
        ];
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        for text in ["yes", "yep"] {
            let next = [
                ("good", 0, 500, REMOTE, Some(0)),
                ("point", 500, 1_000, REMOTE, Some(0)),
                (text, 900, 1_000, REMOTE, Some(1)),
            ];
            let old = named(transcript("o", &said), &names);
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(shown.split(' ').nth(2), Some("-"), "{text}");
            assert!(unmatched.contains(&"ben".to_owned()), "{text}");
        }

        let old = named(transcript("o", &said[..2]), &names[..1]);
        let next = [
            ("good", 0, 500, REMOTE, Some(0)),
            ("point", 500, 1_000, REMOTE, Some(0)),
            ("yes", 600, 900, REMOTE, Some(0)),
        ];
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana ana -", 0));
    }

    #[test]
    fn a_speaker_number_used_for_two_people_never_names_unclear_speech() {
        let pause = [
            ("hello", 0, 400, REMOTE, Some(0)),
            ("there", 1_200, 1_600, REMOTE, Some(0)),
            ("good", 5_000, 5_400, REMOTE, Some(1)),
            ("morning", 5_500, 5_900, REMOTE, Some(1)),
        ];
        let crossing = [
            ("hello", 0, 1_000, REMOTE, Some(0)),
            ("okay", 1_000, 1_400, REMOTE, Some(1)),
            ("good", 5_000, 5_400, REMOTE, Some(1)),
            ("morning", 5_500, 5_900, REMOTE, Some(1)),
        ];
        let heard = |mut said: Vec<Said>, speaker| {
            for word in &mut said {
                word.4 = Some(0);
            }
            for word in said.iter_mut().rev().take(2) {
                word.4 = Some(speaker);
            }
            said
        };
        let mut waited = pause.to_vec();
        waited.insert(1, ("wait", 500, 1_100, REMOTE, Some(0)));
        let mut shifted = waited.clone();
        shifted.truncate(4);
        shifted[3].1 = 4_850;
        let mut early = crossing.to_vec();
        early[0].2 = 550;
        early[1].1 = 550;
        let names = [voice("ana", REMOTE, Some(0)), voice("ben", REMOTE, Some(1))];
        for (old, next, names, shown, lost) in [
            (
                &pause,
                heard(waited.clone(), 0),
                &names[..],
                "ana - ana ben ben",
                vec![],
            ),
            (
                &pause,
                heard(waited.clone(), 0),
                &names[..1],
                "ana - ana - -",
                vec![],
            ),
            (
                &pause,
                heard(shifted, 0),
                &names[..1],
                "ana - ana -",
                vec![],
            ),
            (
                &pause,
                heard(waited, 1),
                &names[..],
                "ana - ana ben ben",
                vec![],
            ),
            (
                &crossing,
                heard(early, 0),
                &names[..],
                "ana - ben ben",
                vec!["ana", "ben"],
            ),
        ] {
            let old = named(transcript("o", old), names);
            let (names, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(
                (names.as_str(), unmatched),
                (shown, lost.into_iter().map(String::from).collect()),
                "{next:?}"
            );
        }
    }

    #[test]
    fn an_unnamed_resumed_part_does_not_take_names_from_the_first_part() {
        let resumed = [
            ("welcome", 0, 700, REMOTE, Some(0)),
            ("back", 700, 1_200, REMOTE, Some(0)),
        ];
        let mut said = TALK.to_vec();
        said.extend(resumed.map(|(text, start, end, channel, _)| {
            (text, start + 3_600, end + 3_600, channel, Some(3))
        }));
        let (shown, unmatched, _) = carry(
            &[both_named(), transcript("p", &resumed)],
            &transcript("n", &said),
        );
        assert_eq!(
            (shown.as_str(), unmatched.len()),
            ("ana ana ben ben - -", 0)
        );
    }

    #[test]
    fn a_resumed_part_whose_place_in_the_recording_is_unknown_gives_nobody_its_names() {
        let resumed = [
            ("welcome", 0, 700, REMOTE, Some(0)),
            ("back", 700, 1_200, REMOTE, Some(0)),
        ];
        let second = named(transcript("p", &resumed), &[voice("cy", REMOTE, Some(0))]);
        let mut said = TALK.to_vec();
        said.extend(resumed.map(|(text, start, end, channel, speaker)| {
            (text, start + 3_000, end + 3_000, channel, speaker)
        }));
        let (shown, unmatched, _) = carry(&[both_named(), second], &transcript("n", &said));
        assert_eq!(shown, "ana ana ben ben - -");
        assert_eq!(unmatched, ["cy"]);
    }

    #[test]
    fn a_resumed_part_is_not_placed_by_the_same_word_on_another_channel() {
        let first = transcript("o", &[("hello", 0, 400, MIC, None)]);
        let second = named(
            transcript("p", &[("hello", 0, 400, REMOTE, Some(0))]),
            &[voice("ana", REMOTE, Some(0))],
        );
        let next = [
            ("hello", 0, 400, MIC, None),
            ("thanks", 0, 400, REMOTE, Some(1)),
            ("hello", 60_000, 60_400, REMOTE, Some(0)),
        ];
        let (shown, unmatched, _) = carry(&[first, second], &transcript("n", &next));
        assert_eq!(shown, "- - -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn a_microphone_name_stays_when_everything_is_heard_on_the_microphone() {
        let said = [
            ("mine", 0, 600, MIC, None),
            ("theirs", 1_000, 1_600, REMOTE, Some(0)),
            ("later", 2_000, 2_600, REMOTE, Some(0)),
        ];
        let names = [voice("me", MIC, None), voice("ana", REMOTE, Some(0))];
        let next = said.map(|(text, start, end, _, _)| (text, start, end, MIC, None));
        let old = named(transcript("o", &said), &names);
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "me - -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn a_resumed_part_that_would_start_inside_the_first_part_gives_nobody_its_names() {
        let hello = ("hello", 0, 400, REMOTE, Some(1));
        let resumed = [hello, ("hi", 500, 900, REMOTE, Some(0))];
        let second = named(transcript("p", &resumed), &[voice("ana", REMOTE, Some(0))]);
        let next = [
            hello,
            ("thanks", 500, 900, REMOTE, Some(0)),
            ("hello", 60_000, 60_400, REMOTE, Some(1)),
            ("hi", 60_500, 60_900, REMOTE, Some(0)),
        ];
        let first = transcript("o", &[hello]);
        let (shown, unmatched, _) = carry(&[first, second], &transcript("n", &next));
        assert_eq!(shown, "- - - -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn a_resumed_part_heard_later_leaves_the_first_part_its_names() {
        let hello = ("hello", 0, 400, REMOTE, Some(0));
        let again = ("hello", 60_000, 60_400, REMOTE, Some(0));
        let ana = || voice("ana", REMOTE, Some(0));
        let first = || named(transcript("o", &[hello]), &[ana()]);
        let second = named(transcript("p", &[hello]), &[ana()]);
        let (shown, unmatched, _) = carry(&[first(), second], &transcript("n", &[hello, again]));
        assert_eq!(shown, "ana -");
        assert_eq!(unmatched, ["ana"]);

        let resumed = [hello, ("back", 700, 1_200, REMOTE, Some(0))];
        let second = transcript("p", &resumed);
        let (shown, unmatched, _) = carry(&[first(), second], &transcript("n", &resumed));
        assert_eq!(shown, "- -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn a_name_that_is_not_carried_still_counts_against_another_name() {
        let old = named(
            transcript(
                "o",
                &[
                    ("alpha", 0, 850, MIC, None),
                    ("hi", 810, 990, REMOTE, Some(1)),
                    ("beta", 1_000, 2_000, REMOTE, Some(1)),
                    ("extra", 2_100, 3_000, REMOTE, Some(1)),
                ],
            ),
            &[voice("me", MIC, None), turn("ben", &["o1"])],
        );
        let next = [
            ("alpha", 0, 1_000, MIXED, None),
            ("beta", 1_000, 2_000, MIC, None),
            ("extra", 2_100, 3_000, MIC, None),
        ];
        let (shown, mut unmatched, _) = carry(&[old], &transcript("n", &next));
        unmatched.sort();
        assert_eq!(shown, "- - -");
        assert_eq!(unmatched, ["ben", "me"]);
    }

    #[test]
    fn a_lone_part_whose_words_fit_as_well_later_gives_nobody_its_names() {
        let said = [("hello", 0, 400, REMOTE, Some(0))];
        let old = named(transcript("o", &said), &[voice("ana", REMOTE, Some(0))]);
        let mut next = vec![said[0], ("thanks", 1_000, 1_400, REMOTE, Some(0))];
        let (shown, unmatched, _) = carry(std::slice::from_ref(&old), &transcript("n", &next));
        assert_eq!((shown.as_str(), unmatched.len()), ("ana -", 0));

        next.push(("hello", 60_000, 60_400, REMOTE, Some(0)));
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "- - -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn words_from_a_channel_that_disappeared_take_no_name_from_the_other() {
        let names = [voice("me", MIC, None), voice("ana", REMOTE, Some(0))];
        let mine = |text, start| (text, start, start + 400, MIC, None);
        let hers = |text, start| (text, start, start + 400, REMOTE, Some(0));
        let mic = |text, start| (text, start, start + 400, MIC, None);
        let remote = |text, start| (text, start, start + 400, REMOTE, None);
        let talking_over = vec![
            mine("we", 0),
            mine("launch", 500),
            mine("monday", 1_000),
            hers("hello", 100),
            hers("review", 600),
            hers("draft", 1_100),
        ];
        let together = vec![
            mine("yes", 0),
            mine("launch", 2_000),
            hers("yes", 50),
            hers("review", 1_000),
        ];
        let echo = vec![
            mine("hello", 50),
            mine("review", 550),
            hers("hello", 0),
            hers("review", 500),
            hers("draft", 1_000),
        ];
        for (old, next, expected) in [
            (
                &talking_over,
                vec![
                    remote("we", 0),
                    remote("hello", 100),
                    remote("launch", 500),
                    remote("review", 600),
                    remote("monday", 1_000),
                    remote("drafts", 1_100),
                ],
                "- ana - ana - -",
            ),
            (
                &talking_over,
                vec![
                    mic("we", 0),
                    mic("hello", 100),
                    mic("launch", 500),
                    mic("review", 600),
                    mic("mondays", 1_000),
                    mic("draft", 1_100),
                ],
                "me - me - - -",
            ),
            (
                &together,
                vec![
                    remote("yes", 0),
                    remote("yes", 50),
                    remote("review", 1_000),
                    remote("launch", 2_000),
                ],
                "- - ana -",
            ),
            (
                &echo,
                vec![
                    remote("hello", 0),
                    remote("reviews", 500),
                    remote("draft", 1_000),
                ],
                "ana ana ana",
            ),
        ] {
            let old = named(transcript("o", old), &names);
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(shown, expected);
            assert!(!unmatched.is_empty());
        }
    }

    #[test]
    fn a_word_both_people_said_at_once_takes_no_name_when_one_channel_disappeared() {
        let said = |text, start, channel, speaker| (text, start, start + 400, channel, speaker);
        let old = [
            said("yeah", 0, MIC, None),
            said("that", 500, MIC, None),
            said("works", 1_000, MIC, None),
            said("yeah", 40, REMOTE, Some(0)),
            said("see", 3_000, REMOTE, Some(0)),
            said("you", 3_500, REMOTE, Some(0)),
            said("monday", 4_000, REMOTE, Some(0)),
        ];
        let next = [
            said("yeah", 10, MIC, None),
            said("that", 500, MIC, None),
            said("works", 1_000, MIC, None),
            said("see", 3_000, MIC, None),
            said("you", 3_500, MIC, None),
            said("monday", 4_000, MIC, None),
        ];
        let me = voice("me", MIC, None);
        let ana = voice("ana", REMOTE, Some(0));
        for (names, lost) in [
            (vec![me.clone()], vec!["me"]),
            (vec![me, ana], vec!["ana", "me"]),
        ] {
            let old = named(transcript("o", &old), &names);
            let (shown, mut unmatched, _) = carry(&[old], &transcript("n", &next));
            unmatched.sort();
            assert_eq!(shown, "- me me - - -");
            assert_eq!(unmatched, lost);
        }
    }

    #[test]
    fn a_repeated_word_that_comes_back_without_its_name_is_reported() {
        let old = [
            ("good", 0, 250, MIC, None),
            ("good", 310, 650, MIC, None),
            ("send", 830, 1_200, MIC, None),
        ];
        let next = [
            ("good", 200, 450, MIC, None),
            ("good", 610, 950, MIC, None),
            ("send", 940, 1_310, MIC, None),
        ];
        let old = named(transcript("o", &old), &[voice("me", MIC, None)]);
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "me - me");
        assert_eq!(unmatched, ["me"]);
    }

    #[test]
    fn a_microphone_phrase_left_only_on_the_remote_channel_is_reported() {
        let mine = [("we", 0), ("launch", 500), ("monday", 1_000)];
        let mic = |text, start| (text, start, start + 400, MIC, None);
        let remote = |text, start| (text, start, start + 400, REMOTE, Some(0));
        let kept = [mic("thanks", 6_000), mic("everyone", 6_500)];
        for (saved_late, heard_late, unmatched) in [
            (None, 300, vec!["me"]),
            (Some(300), 300, vec!["me"]),
            (Some(-50), -50, vec![]),
        ] {
            let mut old = mine.map(|(text, start)| mic(text, start + 100)).to_vec();
            old.extend(kept);
            let echo = |late| mine.map(|(text, start)| remote(text, start + 100 + late));
            old.extend(saved_late.into_iter().flat_map(echo));
            old.push(remote("bye", 3_000));
            let old = named(transcript("o", &old), &[voice("me", MIC, None)]);
            let mut next = kept.to_vec();
            next.extend(echo(heard_late));
            next.push(remote("bye", 3_000));
            let (shown, lost, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(shown, "me me - - - -");
            assert_eq!(lost, unmatched);
        }
    }

    #[test]
    fn remote_words_left_on_the_microphone_without_their_name_are_reported() {
        let far = |text, start| (text, start, start + 400, REMOTE, Some(0));
        let mic = |text, start| (text, start, start + 400, MIC, None);
        let first = [
            far("launch", 0),
            far("today", 500),
            far("draft", 1_000),
            far("ready", 1_500),
        ];
        let last = [far("thanks", 5_000), far("everyone", 5_500)];
        let bye = ("bye", 9_000, 9_400, REMOTE, Some(1));
        let ana = voice("ana", REMOTE, Some(0));
        let ben = voice("ben", REMOTE, Some(1));
        let one_turn = turn("ana", &["o0", "o1", "o2", "o3"]);
        for (names, said, first_again, last_again, shown, lost) in [
            (
                vec![ana.clone()],
                None,
                first.to_vec(),
                vec![mic("thanks", 5_000), mic("everyone", 5_500)],
                "ana ana ana ana - -",
                vec!["ana"],
            ),
            (
                vec![one_turn],
                None,
                vec![
                    first[0],
                    first[1],
                    ("draft", 1_150, 1_650, REMOTE, Some(0)),
                    mic("ready", 1_500),
                ],
                last.to_vec(),
                "ana ana ana - - -",
                vec!["ana"],
            ),
            (
                vec![ana.clone(), ben],
                Some(bye),
                first.to_vec(),
                vec![mic("thanks", 5_000), last[1], mic("bye", 9_000)],
                "ana ana ana ana - ana -",
                vec!["ben", "ana"],
            ),
            (
                vec![ana.clone()],
                None,
                first.to_vec(),
                last.to_vec(),
                "ana ana ana ana ana ana",
                vec![],
            ),
            (
                vec![ana.clone()],
                None,
                first.to_vec(),
                vec![last[0], mic("thanks", 5_030), last[1]],
                "ana ana ana ana ana - ana",
                vec![],
            ),
            (
                vec![ana.clone()],
                None,
                first.to_vec(),
                vec![far("thank", 5_000), mic("thanks", 5_030), last[1]],
                "ana ana ana ana ana - ana",
                vec![],
            ),
            (
                vec![ana],
                Some(mic("thanks", 5_050)),
                first.to_vec(),
                vec![mic("thanks", 5_050), last[1]],
                "ana ana ana ana - ana",
                vec!["ana"],
            ),
            (
                vec![voice("ana", REMOTE, Some(0))],
                None,
                first.to_vec(),
                vec![mic("then", 5_000), last[1]],
                "ana ana ana ana - ana",
                vec!["ana"],
            ),
            (
                vec![voice("ana", REMOTE, Some(0))],
                None,
                first.to_vec(),
                vec![last[1]],
                "ana ana ana ana ana",
                vec![],
            ),
        ] {
            let old: Vec<Said> = first.into_iter().chain(last).chain(said).collect();
            let old = named(transcript("o", &old), &names);
            let next: Vec<Said> = first_again.into_iter().chain(last_again).collect();
            let (carried, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(
                (carried.as_str(), unmatched),
                (
                    shown,
                    lost.iter().map(|id| id.to_string()).collect::<Vec<_>>()
                )
            );
        }
    }

    #[test]
    fn an_echo_on_the_microphone_takes_no_name_when_the_remote_channel_disappeared() {
        let mic = |text, start| (text, start, start + 400, MIC, None);
        let remote = |text, start| (text, start, start + 400, REMOTE, Some(0));
        let old = [
            mic("hello", 50),
            mic("review", 550),
            mic("thanks", 5_000),
            remote("hello", 0),
            remote("review", 500),
            remote("draft", 1_000),
        ];
        let old = named(transcript("o", &old), &[voice("me", MIC, None)]);
        let next = [
            mic("hello", 50),
            mic("review", 550),
            mic("draft", 1_000),
            mic("thanks", 5_000),
        ];
        let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
        assert_eq!(shown, "- - - me");
        assert_eq!(unmatched, ["me"]);
    }

    #[test]
    fn two_copies_at_once_from_two_channels_leave_the_name_off() {
        let far = |text, start, end| (text, start, end, REMOTE, Some(0));
        let mic = |text, start, end| (text, start, end, MIC, None);
        let me = [voice("me", MIC, None)];
        let said = [
            mic("plan", 0, 206),
            mic("launch", 3_000, 3_400),
            far("yes", 0, 223),
            far("review", 6_000, 6_400),
        ];
        let old = [named(transcript("o", &said), &me)];
        let rest = [mic("launch", 3_000, 3_400), mic("review", 6_000, 6_400)];
        let again = |copies: [Said; 2]| {
            let next: Vec<Said> = copies.into_iter().chain(rest).collect();
            let (shown, unmatched, _) = carry(&old, &transcript("n", &next));
            (shown, unmatched)
        };
        assert_eq!(
            again([mic("plan", 26, 249), mic("plan", 49, 255)]),
            ("- - me -".to_owned(), vec!["me".to_owned()])
        );
        assert_eq!(
            again([mic("plan", 20, 220), mic("plan", 400, 600)]),
            ("me - me -".to_owned(), Vec::new())
        );

        let plan = [mic("plan", 26, 249), mic("plan", 49, 255)];
        let numbered = |text, start, end, channel, extra: &[Said]| {
            let mut next: Vec<Said> = plan.into_iter().chain([rest[0]]).collect();
            next.push((text, start, end, channel, Some(1)));
            next.extend(extra);
            let mut next = transcript("n", &next);
            if channel == REMOTE {
                next.words[3].metadata = Some(json!({"source_channel_restored": true}));
            }
            let (shown, unmatched, _) = carry(&old, &next);
            (shown, unmatched)
        };
        for channel in [REMOTE, MIXED] {
            assert_eq!(
                numbered("review", 6_000, 6_400, channel, &[]),
                ("- - me -".to_owned(), vec!["me".to_owned()])
            );
        }
        assert_eq!(
            numbered("yes", 10, 230, REMOTE, &[rest[1]]),
            ("me - me - -".to_owned(), Vec::new())
        );
        assert_eq!(
            again([mic("plan", 26, 249), far("plan", 49, 255)]),
            ("me - me -".to_owned(), Vec::new())
        );
    }

    #[test]
    fn a_disputed_copy_keeps_its_name_only_at_the_exact_saved_time() {
        let far = |text, start, end| (text, start, end, REMOTE, Some(0));
        let mic = |text, start, end| (text, start, end, MIC, None);
        let estimated = json!({"timing": {"source": "provider_segment_interpolated"}});
        let rest = [mic("launch", 4_000, 4_400), mic("review", 6_000, 6_400)];
        let exact = (2_000, 2_200);
        let later = (2_130, 2_360);
        for (theirs, copies, guess, shown) in [
            ((2_230, 2_380), vec![exact, later], "", "me - me -"),
            ((2_230, 2_380), vec![later, exact], "", "- me me -"),
            ((2_100, 2_380), vec![exact, exact], "", "- - me -"),
            ((2_230, 2_380), vec![exact, later, exact], "", "- - - me -"),
            ((2_230, 2_380), vec![(2_001, 2_201), later], "", "- - me -"),
            ((2_230, 2_380), vec![(2_000, 2_201), later], "", "- - me -"),
            ((2_230, 2_380), vec![(1_999, 2_200), later], "", "- - me -"),
            ((2_100, 2_380), vec![exact, later], "", "- - me -"),
            ((2_230, 2_380), vec![exact, later], "o", "- - me -"),
            ((2_230, 2_380), vec![exact, later], "n", "- - me -"),
        ] {
            let said = [
                mic("plan", exact.0, exact.1),
                rest[0],
                far("yes", theirs.0, theirs.1),
                far("review", 6_000, 6_400),
            ];
            let mut old = named(transcript("o", &said), &[voice("me", MIC, None)]);
            let plans = copies
                .into_iter()
                .map(|(start, end)| mic("plan", start, end));
            let next: Vec<Said> = plans.chain(rest).collect();
            let mut next = transcript("n", &next);
            for source in [&mut old, &mut next] {
                if source.id == guess {
                    source.words[0].metadata = Some(estimated.clone());
                }
            }
            let (carried, unmatched, _) = carry(&[old], &next);
            assert_eq!(
                (carried.as_str(), unmatched),
                (shown, vec!["me".to_owned()])
            );
        }
    }

    #[test]
    fn a_reworded_word_under_a_missing_voice_keeps_its_name_only_when_that_voice_is_accounted_for()
    {
        let far = |text, start, end| (text, start, end, REMOTE, Some(0));
        let mic = |text, start, end| (text, start, end, MIC, None);
        let launch = mic("launch", 5_000, 5_400);
        let mine = [mic("plan", 2_000, 2_206), launch];
        let review = far("review", 8_000, 8_400);
        let both = [mine[0], launch, far("yes", 2_000, 2_223), review];
        let alone = [mine[0], launch, review];
        let plans = mic("plans", 2_020, 2_230);
        let yep = mic("yep", 2_010, 2_230);
        let yes = mic("yes", 2_010, 2_230);
        let plan = mic("plan", 2_010, 2_210);
        let later = mic("launches", 5_000, 5_400);
        for (said, again, restored, shown, asks) in [
            (&both[..], vec![plans, yep, launch], true, "- - me -", true),
            (&both, vec![plans, yes, launch], true, "me - me -", true),
            (&both, vec![plan, yep, launch], true, "me - me -", false),
            (&both, vec![plan, yes, later], true, "me - me -", false),
            (&both, vec![plans, launch], false, "me me -", false),
            (&alone, vec![plans, launch], true, "me me -", false),
        ] {
            let old = named(transcript("o", said), &[voice("me", MIC, None)]);
            let next: Vec<Said> = again
                .into_iter()
                .chain([("review", 8_000, 8_400, REMOTE, Some(1))])
                .collect();
            let mut next = transcript("n", &next);
            next.words.last_mut().unwrap().metadata =
                Some(json!({"source_channel_restored": restored}));
            let (carried, unmatched, _) = carry(&[old], &next);
            assert_eq!((carried.as_str(), !unmatched.is_empty()), (shown, asks));
        }
    }

    #[test]
    fn a_word_only_the_missing_voice_said_stays_unnamed() {
        let far = |text, start, end| (text, start, end, REMOTE, Some(0));
        let mic = |text, start, end| (text, start, end, MIC, None);
        let said = [
            mic("plan", 0, 206),
            mic("launch", 3_000, 3_400),
            far("yes", 0, 223),
            far("review", 6_000, 6_400),
        ];
        let old = [named(transcript("o", &said), &[voice("me", MIC, None)])];
        let again = |text, channel, restored: bool| {
            let mut next = transcript(
                "n",
                &[
                    mic(text, 10, 230),
                    mic("launch", 3_000, 3_400),
                    ("review", 6_000, 6_400, channel, Some(1)),
                ],
            );
            next.words[2].metadata = Some(json!({"source_channel_restored": restored}));
            let (shown, unmatched, _) = carry(&old, &next);
            (shown, unmatched)
        };
        for (channel, restored) in [(REMOTE, true), (MIXED, false)] {
            for unclear in ["yes", "yep", "plans"] {
                assert_eq!(
                    again(unclear, channel, restored),
                    ("- me -".to_owned(), vec!["me".to_owned()])
                );
            }
            assert_eq!(
                again("plan", channel, restored),
                ("me me -".to_owned(), Vec::new())
            );
        }
        assert_eq!(
            again("yes", REMOTE, false),
            ("me me -".to_owned(), Vec::new())
        );
    }

    #[test]
    fn an_empty_transcript_does_not_stop_a_lone_part_from_being_looked_for_later() {
        let said = [("hello", 0, 400, REMOTE, Some(0))];
        let empty = transcript("e", &[]);
        let once = [said[0], ("thanks", 1_000, 1_400, REMOTE, Some(0))];
        let again = [&once[..], &[("hello", 60_000, 60_400, REMOTE, Some(0))]].concat();
        for name in [voice("ana", REMOTE, Some(0)), turn("ana", &["o0"])] {
            let part = named(transcript("o", &said), &[name]);
            for sources in [[empty.clone(), part.clone()], [part.clone(), empty.clone()]] {
                let (shown, unmatched, _) = carry(&sources, &transcript("n", &once));
                assert_eq!((shown.as_str(), unmatched.len()), ("ana -", 0));

                let (shown, unmatched, _) = carry(&sources, &transcript("n", &again));
                assert_eq!(shown, "- - -");
                assert_eq!(unmatched, ["ana"]);
            }
        }
    }

    #[test]
    fn a_later_part_is_looked_for_later_while_no_earlier_part_has_been_found() {
        let said = |text, start| (text, start, start + 400, REMOTE, Some(0));
        let reworded = transcript("o", &[said("welcome", 0)]);
        let mut untimed = reworded.clone();
        (untimed.words[0].start_ms, untimed.words[0].end_ms) = (None, None);
        for first in [reworded, untimed] {
            for name in [voice("ana", REMOTE, Some(0)), turn("ana", &["p0"])] {
                let second = named(transcript("p", &[said("hello", 0)]), &[name]);
                let next = [said("hello", 0), said("thanks", 1_000)];
                let again = [&next[..], &[said("hello", 60_000)]].concat();
                let (shown, unmatched, _) =
                    carry(&[first.clone(), second], &transcript("n", &again));
                assert_eq!(shown, "- - -");
                assert_eq!(unmatched, ["ana"]);
            }

            let clear = [said("we", 0), said("launch", 500), said("today", 1_000)];
            let second = named(transcript("p", &clear), &[voice("ana", REMOTE, Some(0))]);
            let next = [&clear[..], &[said("hello", 60_000)]].concat();
            let (shown, unmatched, _) = carry(&[first, second], &transcript("n", &next));
            assert_eq!((shown.as_str(), unmatched.len()), ("ana ana ana -", 0));
        }
    }

    #[test]
    fn a_later_part_is_looked_for_later_after_a_part_that_was_found() {
        let said = |text, start, speaker| (text, start, start + 400, REMOTE, Some(speaker));
        let welcome = said("welcome", 0, 0);
        let first = named(
            transcript("o", &[welcome]),
            &[voice("ben", REMOTE, Some(0))],
        );
        let next = [
            welcome,
            said("hello", 2_000, 0),
            said("there", 2_500, 0),
            said("thanks", 3_000, 0),
        ];
        let again = [&next[..], &[said("hello", 62_000, 1)]].concat();
        for name in [voice("ana", REMOTE, Some(1)), turn("ana", &["p0"])] {
            let second = transcript("p", &[said("hello", 2_000, 1)]);
            let sources = [first.clone(), named(second, &[name])];
            let (shown, unmatched, _) = carry(&sources, &transcript("n", &again));
            assert_eq!(shown, "ben - - - -");
            assert_eq!(unmatched, ["ana"]);
        }

        let second = transcript("p", &[said("hello", 2_000, 1), said("there", 2_500, 1)]);
        let second = named(second, &[voice("ana", REMOTE, Some(1))]);
        let (shown, unmatched, _) = carry(&[first, second], &transcript("n", &again));
        assert_eq!((shown.as_str(), unmatched.len()), ("ben ana ana - -", 0));
    }

    #[test]
    fn a_lone_part_with_people_talking_over_each_other_is_looked_for_later() {
        let mixed = |text, start| (text, start, start + 300, MIXED_CHANNEL, None);
        let saved = [
            ("we", 0, 400, MIC, None),
            ("yes", 500, 900, MIC, None),
            ("we", 0, 200, REMOTE, Some(0)),
        ];
        let names = [voice("me", MIC, None), voice("ana", REMOTE, Some(0))];
        let old = named(transcript("o", &saved), &names);
        let next = [
            mixed("we", 50),
            mixed("we", 400),
            mixed("yes", 550),
            mixed("we", 14_600),
            mixed("yes", 15_100),
        ];
        let (shown, mut unmatched, _) = carry(&[old], &transcript("n", &next));
        unmatched.sort();
        assert_eq!(shown, "- - - - -");
        assert_eq!(unmatched, ["ana", "me"]);
    }

    #[test]
    fn a_part_is_found_later_only_when_enough_different_words_are() {
        let said = |text, start, end| (text, start, end, REMOTE, Some(0));
        let ana = || voice("ana", REMOTE, Some(0));
        let yeah = [said("yeah", 0, 200), said("yeah", 300, 500)];
        let split = [said("cannot", 0, 500), said("uh", 500, 600)];
        for (own, next, lone) in [
            (
                yeah,
                vec![yeah[0], yeah[1], said("yeah", 60_000, 60_200)],
                ("- - -", 1),
            ),
            (
                split,
                vec![
                    said("can", 0, 250),
                    said("not", 250, 500),
                    said("uh", 10_000, 10_100),
                ],
                ("ana ana -", 0),
            ),
        ] {
            let next = transcript("n", &next);
            let first = named(transcript("o", &own[..1]), &[ana()]);
            let (shown, unmatched, _) = carry(&[first, transcript("p", &own)], &next);
            assert_eq!(shown, "- - -");
            assert_eq!(unmatched, ["ana"]);

            let (shown, unmatched, _) = carry(&[named(transcript("o", &own), &[ana()])], &next);
            assert_eq!((shown.as_str(), unmatched.len()), lone);
        }
    }

    #[test]
    fn one_matching_word_does_not_place_a_fragment_of_a_longer_recording() {
        let said = |text, start| (text, start, start + 300, REMOTE, Some(0));
        let goes_on = [
            said("we", 2_000),
            said("launch", 2_500),
            said("on", 3_000),
            said("monday", 3_500),
        ];
        for (old, heard, right, lost) in [
            (vec![said("hello", 0)], vec![said("hello", 0)], "-", true),
            (
                vec![said("yeah", 0), said("yeah", 350)],
                vec![said("yeah", 200)],
                "-",
                true,
            ),
            (
                vec![said("yeah", 0), said("yeah", 350)],
                vec![said("yeah", 0), said("yeah", 350)],
                "- -",
                true,
            ),
            (
                vec![said("hello", 0), said("there", 400)],
                vec![said("there", 0), said("hello", 400)],
                "- -",
                true,
            ),
            (
                vec![said("hello", 0), said("there", 100)],
                vec![said("there", 50), said("hello", 150)],
                "ana ana",
                false,
            ),
            (
                vec![said("hello", 0), said("there", 400)],
                vec![said("hello", 0), said("there", 400)],
                "ana ana",
                false,
            ),
        ] {
            let old = named(transcript("o", &old), &[voice("ana", REMOTE, Some(0))]);
            let next = [&heard[..], &goes_on].concat();
            let (shown, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(shown, format!("{right} - - - -"));
            assert_eq!(!unmatched.is_empty(), lost);
        }
    }

    #[test]
    fn a_repeated_word_counts_once_wherever_a_part_is_looked_for() {
        let said = |start| ("hello", start, start + 200, REMOTE, Some(0));
        let old = named(
            transcript("o", &[said(0), said(350), said(700)]),
            &[voice("ana", REMOTE, Some(0))],
        );
        let next = transcript("n", &[said(50), said(1_200), said(60_000), said(60_350)]);
        let (shown, unmatched, _) = carry(&[old], &next);
        assert_eq!(shown, "- - - -");
        assert_eq!(unmatched, ["ana"]);
    }

    #[test]
    fn a_part_is_looked_for_in_time_order_across_channels() {
        let mic = |text, start| (text, start, start + 300, MIC, None);
        let far = |text, start| (text, start, start + 300, REMOTE, Some(0));
        let own = [
            mic("hi", 0),
            mic("thanks", 5_000),
            far("hello", 1_000),
            far("everyone", 5_000),
        ];
        let later = own.map(|(text, start, end, channel, number)| {
            (text, start + 60_000, end + 60_000, channel, number)
        });
        let old = named(transcript("o", &own), &[voice("ana", REMOTE, Some(0))]);
        let next = transcript("n", &[own, later].concat());
        let (shown, unmatched, _) = carry(&[old], &next);
        assert_eq!(shown, "- - - - - - - -");
        assert_eq!(unmatched, ["ana"]);

        let mixed = |text, start| (text, start, start + 100, MIXED_CHANNEL, None);
        let old = named(
            transcript("o", &[mic("yeah", 800), far("yeah", 0)]),
            &[voice("ana", REMOTE, Some(0))],
        );
        let next = [
            mixed("yeah", 400),
            mixed("yeah", 900),
            mixed("we", 2_000),
            mixed("go", 2_300),
            mixed("now", 2_600),
        ];
        let next = transcript("n", &next);
        let heard = Timeline::new(
            next.words
                .iter()
                .enumerate()
                .map(|(index, word)| (word.start_ms.unwrap(), word.end_ms.unwrap(), index)),
        );
        assert!(rests_on_one_word(
            &read_speech(&old.words, &old.speaker_hints),
            &read_speech(&next.words, &next.speaker_hints),
            &heard,
        ));
    }

    #[test]
    fn a_part_said_again_later_is_found_however_its_words_are_stored() {
        let word = |text, start, channel, number| (text, start, start + 300, channel, number);
        let mixed = |text, start| word(text, start, MIXED_CHANNEL, None);
        let far = |text, start, number| word(text, start, REMOTE, Some(number));
        let mic = |text, start| word(text, start, MIC, None);
        let hello = far("hello", 1_000, 0);
        let yeah = [mixed("yeah", 0), mic("yeah", 100), far("okay", 600, 0)];
        for (old, heard) in [
            (
                vec![hello, mic("thanks", 5_000), far("everyone", 5_000, 1)],
                vec![
                    mixed("hello", 1_000),
                    mixed("thanks", 5_000),
                    mixed("everyone", 5_000),
                ],
            ),
            (
                vec![hello, far("thanks", 5_000, 1), far("everyone", 5_000, 2)],
                vec![hello, far("thanks", 5_000, 1), far("everyone", 5_000, 2)],
            ),
            (
                yeah.to_vec(),
                vec![mic("yeah", 100), far("yeah", 0, 1), far("okay", 600, 0)],
            ),
            (
                vec![mic("understood", 2_000), mic("perfectly", 3_000), hello],
                vec![
                    hello,
                    far("understood", 2_000, 1),
                    far("perfectly", 3_000, 1),
                ],
            ),
        ] {
            let later = heard.iter().map(|(text, start, end, channel, number)| {
                (*text, start + 60_000, end + 60_000, *channel, *number)
            });
            let next: Vec<_> = heard.iter().copied().chain(later).collect();
            let old = named(transcript("o", &old), &[voice("ana", REMOTE, Some(0))]);
            let (_, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(unmatched, ["ana"], "{next:?}");
        }
    }

    #[test]
    fn the_same_word_twice_does_not_place_a_fragment() {
        let okay = ("okay", 1_000, 1_300, REMOTE, Some(0));
        let goes_on = ["we", "go", "now", "then"].map(|text| (text, 3_000, 3_300, REMOTE, Some(1)));
        for (old, heard) in [
            (
                [
                    ("yeah", 0, 600, MIC, None),
                    ("yeah", 0, 100, REMOTE, Some(1)),
                    okay,
                ],
                [
                    ("yeah", 400, 500, MIXED_CHANNEL, None),
                    ("yeah", 800, 900, MIXED_CHANNEL, None),
                    ("ok", 1_000, 1_300, REMOTE, Some(0)),
                ],
            ),
            (
                [
                    ("yeah", 100, 400, MIC, None),
                    ("yeah", 0, 300, REMOTE, Some(1)),
                    okay,
                ],
                [
                    ("yeah", 0, 300, MIXED_CHANNEL, None),
                    ("yeah", 100, 400, REMOTE, Some(1)),
                    ("ok", 1_000, 1_300, REMOTE, Some(0)),
                ],
            ),
        ] {
            let old = named(transcript("o", &old), &[voice("ana", REMOTE, Some(0))]);
            let next = [&heard[..], &goes_on].concat();
            let (_, unmatched, _) = carry(&[old], &transcript("n", &next));
            assert_eq!(unmatched, ["ana"], "{next:?}");
        }
    }
}
