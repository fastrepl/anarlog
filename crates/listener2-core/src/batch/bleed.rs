use std::collections::BTreeMap;

use owhisper_interface::batch::{Alternatives, Response, Word};

const BLEED_MAX_START_DELTA_SECS: f64 = 1.0;
const BLEED_OVERLAP_TOLERANCE_SECS: f64 = 0.75;
const BLEED_MAX_GAP_SECS: f64 = 1.0;
const BLEED_MIN_MATCHED_WORDS: usize = 2;
const MIC_CHANNEL: i32 = 0;
const REMOTE_CHANNEL: i32 = 1;

/// Suppresses remote call audio that leaked through speakers into the direct
/// microphone (channel 0) and was transcribed identically alongside a remote
/// channel. Handles both multichannel responses (`results.channels.len() >= 2`)
/// and single-channel responses whose words carry explicit `word.channel` tags
/// (`0` for mic and `1`+ for remote, e.g., Gladia). Leaves mono and
/// mixed-capture responses untouched.
pub(super) fn suppress_cross_channel_bleed(response: &mut Response) {
    match response.results.channels.as_mut_slice() {
        [] => {}
        [channel] => {
            for alternative in &mut channel.alternatives {
                suppress_single_channel_vector_bleed(alternative);
            }
        }
        [mic_channel, remote_channels @ ..] => {
            for mic_alt in &mut mic_channel.alternatives {
                if mic_alt.words.len() < BLEED_MIN_MATCHED_WORDS {
                    continue;
                }
                let mic_refs = sorted_indexed_words(&mic_alt.words);
                let mut suppress = vec![false; mic_alt.words.len()];
                for remote_channel in remote_channels.iter() {
                    let Some(remote_alt) = remote_channel.alternatives.first() else {
                        continue;
                    };
                    if remote_alt.words.len() < BLEED_MIN_MATCHED_WORDS {
                        continue;
                    }
                    let remote_refs = sorted_words(&remote_alt.words);
                    mark_bleed_words(&mic_refs, &remote_refs, &mut suppress);
                }
                apply_suppression(mic_alt, &suppress);
            }
        }
    }
}

fn suppress_single_channel_vector_bleed(alternative: &mut Alternatives) {
    // Mixed-capture mono providers tag diarized words with channel 2 and leave
    // unlabeled words on channel 0. Require channel 1 (RemoteParty) so those
    // responses are never mistaken for multichannel captures.
    let has_mic = alternative
        .words
        .iter()
        .any(|word| word.channel == MIC_CHANNEL);
    let has_remote = alternative
        .words
        .iter()
        .any(|word| word.channel == REMOTE_CHANNEL);
    if !has_mic || !has_remote {
        return;
    }

    let mut mic_refs: Vec<(usize, &Word)> = alternative
        .words
        .iter()
        .enumerate()
        .filter(|(_, word)| word.channel == MIC_CHANNEL)
        .collect();
    if mic_refs.len() < BLEED_MIN_MATCHED_WORDS {
        return;
    }
    mic_refs.sort_by(|(_, left), (_, right)| left.start.total_cmp(&right.start));

    let mut remote_by_channel: BTreeMap<i32, Vec<&Word>> = BTreeMap::new();
    for word in &alternative.words {
        if word.channel >= REMOTE_CHANNEL {
            remote_by_channel
                .entry(word.channel)
                .or_default()
                .push(word);
        }
    }

    let mut suppress = vec![false; alternative.words.len()];
    for mut remote_refs in remote_by_channel.into_values() {
        if remote_refs.len() < BLEED_MIN_MATCHED_WORDS {
            continue;
        }
        remote_refs.sort_by(|left, right| left.start.total_cmp(&right.start));
        mark_bleed_words(&mic_refs, &remote_refs, &mut suppress);
    }

    apply_suppression(alternative, &suppress);
}

fn sorted_indexed_words(words: &[Word]) -> Vec<(usize, &Word)> {
    let mut indexed: Vec<(usize, &Word)> = words.iter().enumerate().collect();
    indexed.sort_by(|(_, left), (_, right)| left.start.total_cmp(&right.start));
    indexed
}

fn sorted_words(words: &[Word]) -> Vec<&Word> {
    let mut refs: Vec<&Word> = words.iter().collect();
    refs.sort_by(|left, right| left.start.total_cmp(&right.start));
    refs
}

fn normalize_bleed_token(word: &Word) -> String {
    let text = if word.word.trim().is_empty() {
        word.punctuated_word.as_deref().unwrap_or("")
    } else {
        word.word.as_str()
    };
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn words_time_aligned(mic: &Word, remote: &Word) -> bool {
    let mic_end = mic.end.max(mic.start);
    let remote_end = remote.end.max(remote.start);
    (mic.start - remote.start).abs() <= BLEED_MAX_START_DELTA_SECS
        && mic.start <= remote_end + BLEED_OVERLAP_TOLERANCE_SECS
        && remote.start <= mic_end + BLEED_OVERLAP_TOLERANCE_SECS
}

fn word_midpoint(word: &Word) -> f64 {
    0.5 * (word.start + word.end.max(word.start))
}

fn word_time_delta(mic: &Word, remote: &Word) -> f64 {
    (word_midpoint(mic) - word_midpoint(remote)).abs()
}

/// Marks confirmed remote-to-mic bleed words in `suppress` (indexed by the
/// original word index stored in `mic_refs`). Requires a time-aligned
/// monotonic contiguous run of at least two matching words so independent
/// single-word backchannels and distinct overlapping speech stay intact.
fn mark_bleed_words(mic_refs: &[(usize, &Word)], remote_refs: &[&Word], suppress: &mut [bool]) {
    if mic_refs.len() < BLEED_MIN_MATCHED_WORDS || remote_refs.len() < BLEED_MIN_MATCHED_WORDS {
        return;
    }

    let mic_norm: Vec<String> = mic_refs
        .iter()
        .map(|(_, word)| normalize_bleed_token(word))
        .collect();
    let remote_norm: Vec<String> = remote_refs
        .iter()
        .map(|word| normalize_bleed_token(word))
        .collect();

    // Find the longest monotonic 1-to-1 sequence of time-aligned identical
    // tokens (patience-sorting LIS on remote index).
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut prev: Vec<Option<usize>> = Vec::new();
    let mut tails: Vec<usize> = Vec::new();

    let mut remote_lo = 0usize;
    for (mi, &(_, mic_word)) in mic_refs.iter().enumerate() {
        if mic_norm[mi].is_empty() || !mic_word.start.is_finite() {
            continue;
        }
        let window_start = mic_word.start - BLEED_MAX_START_DELTA_SECS;
        while remote_lo < remote_refs.len() && remote_refs[remote_lo].start < window_start {
            remote_lo += 1;
        }
        let mut matching_ris = Vec::new();
        for (ri, remote_word) in remote_refs.iter().enumerate().skip(remote_lo) {
            if !remote_word.start.is_finite() {
                continue;
            }
            if remote_word.start > mic_word.start + BLEED_MAX_START_DELTA_SECS {
                break;
            }
            if !remote_norm[ri].is_empty()
                && mic_norm[mi] == remote_norm[ri]
                && words_time_aligned(mic_word, remote_word)
            {
                matching_ris.push(ri);
            }
        }
        for ri in matching_ris.into_iter().rev() {
            let pos = tails.partition_point(|&pair_idx| pairs[pair_idx].1 < ri);
            // When two microphone words compete for the same remote word at the
            // same run length, keep the pairing with tighter midpoint timing so
            // a closer echo is suppressed instead of an immediate human repeat.
            if let Some(&existing_idx) = tails.get(pos) {
                let (existing_mi, existing_ri) = pairs[existing_idx];
                let new_delta = word_time_delta(mic_word, remote_refs[ri]);
                let existing_delta =
                    word_time_delta(mic_refs[existing_mi].1, remote_refs[existing_ri]);
                if existing_ri == ri
                    && new_delta.partial_cmp(&existing_delta) != Some(std::cmp::Ordering::Less)
                {
                    continue;
                }
            }
            let parent = pos.checked_sub(1).map(|idx| tails[idx]);
            let pair_idx = pairs.len();
            pairs.push((mi, ri));
            prev.push(parent);
            if pos == tails.len() {
                tails.push(pair_idx);
            } else {
                tails[pos] = pair_idx;
            }
        }
    }

    if tails.len() < BLEED_MIN_MATCHED_WORDS {
        return;
    }

    let mut matched = Vec::with_capacity(tails.len());
    let mut cursor = tails.last().copied();
    while let Some(pair_idx) = cursor {
        matched.push(pairs[pair_idx]);
        cursor = prev[pair_idx];
    }
    matched.reverse();

    let mut run_start = 0usize;
    while run_start < matched.len() {
        let mut run_end = run_start + 1;
        while run_end < matched.len() {
            let (prev_mi, prev_ri) = matched[run_end - 1];
            let (next_mi, next_ri) = matched[run_end];
            let prev_word = mic_refs[prev_mi].1;
            let next_word = mic_refs[next_mi].1;
            let prev_end = prev_word.end.max(prev_word.start);
            let gap = next_word.start - prev_end;
            // Only exact contiguous lexical duplicate runs (allowing standalone
            // punctuation tokens between matched words) qualify as bleed.
            let mic_contiguous = ((prev_mi + 1)..next_mi).all(|idx| mic_norm[idx].is_empty());
            let remote_contiguous = ((prev_ri + 1)..next_ri).all(|idx| remote_norm[idx].is_empty());
            if mic_contiguous && remote_contiguous && gap <= BLEED_MAX_GAP_SECS {
                run_end += 1;
            } else {
                break;
            }
        }

        let run = &matched[run_start..run_end];
        if run.len() >= BLEED_MIN_MATCHED_WORDS {
            for &(mi, _) in run {
                suppress[mic_refs[mi].0] = true;
            }
            for pair in run.windows(2) {
                let (prev_mi, _) = pair[0];
                let (next_mi, _) = pair[1];
                for mid_mi in (prev_mi + 1)..next_mi {
                    if mic_norm[mid_mi].is_empty() {
                        suppress[mic_refs[mid_mi].0] = true;
                    }
                }
            }
        }

        run_start = run_end;
    }
}

fn apply_suppression(alternative: &mut Alternatives, suppress: &[bool]) {
    if !suppress.iter().any(|&flag| flag) {
        return;
    }

    let mut index = 0usize;
    alternative.words.retain(|_| {
        let keep = !suppress[index];
        index += 1;
        keep
    });
    // Rebuild transcript text from surviving words so downstream fallback
    // tokenization never resurrects suppressed bleed when channel 0 empties.
    alternative.transcript = alternative
        .words
        .iter()
        .map(|word| word.punctuated_word.as_deref().unwrap_or(&word.word).trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
}

#[cfg(test)]
mod tests {
    use owhisper_interface::batch::{Alternatives, Channel, Response, Results, Word};

    use super::*;

    fn word(text: &str, start: f64, end: f64, channel: i32, speaker: Option<usize>) -> Word {
        Word {
            word: text.to_string(),
            start,
            end,
            confidence: 1.0,
            channel,
            speaker,
            punctuated_word: Some(text.to_string()),
        }
    }

    fn channel_from_words(words: Vec<Word>) -> Channel {
        Channel {
            alternatives: vec![Alternatives {
                transcript: words
                    .iter()
                    .map(|word| word.word.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                confidence: 1.0,
                words,
            }],
        }
    }

    fn response_from_channels(channels: Vec<Channel>) -> Response {
        Response {
            metadata: serde_json::json!({}),
            results: Results { channels },
        }
    }

    #[test]
    fn suppresses_multichannel_bleed_but_keeps_distinct_speech_and_backchannels() {
        let mut response = response_from_channels(vec![
            channel_from_words(vec![
                word("Sounds", 0.0, 0.4, 0, Some(0)),
                word("good.", 0.4, 0.9, 0, Some(0)),
                word("Let's", 2.08, 2.35, 0, Some(0)),
                word("ship", 2.35, 2.65, 0, Some(0)),
                word("this", 2.65, 2.85, 0, Some(0)),
                word("on", 2.85, 3.05, 0, Some(0)),
                word("Friday", 3.05, 3.55, 0, Some(0)),
                word("Yeah.", 5.05, 5.35, 0, Some(0)),
                word("Let's", 9.0, 9.3, 0, Some(0)),
                word("ship", 9.3, 9.6, 0, Some(0)),
                word("on", 9.6, 9.8, 0, Some(0)),
                word("Friday.", 9.8, 10.2, 0, Some(0)),
            ]),
            channel_from_words(vec![
                word("Ready", 0.0, 0.4, 1, Some(1)),
                word("now.", 0.4, 0.9, 1, Some(1)),
                word("Let's", 2.00, 2.30, 1, Some(1)),
                word("ship", 2.30, 2.60, 1, Some(1)),
                word("this", 2.60, 2.80, 1, Some(1)),
                word("on", 2.80, 3.00, 1, Some(1)),
                word("Friday.", 3.00, 3.50, 1, Some(1)),
                word("Yeah", 5.00, 5.30, 1, Some(1)),
            ]),
        ]);

        suppress_cross_channel_bleed(&mut response);

        let mic_alt = &response.results.channels[0].alternatives[0];
        let remote_alt = &response.results.channels[1].alternatives[0];

        let mic_words: Vec<&str> = mic_alt.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(
            mic_words,
            vec!["Sounds", "good.", "Yeah.", "Let's", "ship", "on", "Friday."]
        );
        assert_eq!(
            mic_alt.transcript,
            "Sounds good. Yeah. Let's ship on Friday."
        );

        let remote_words: Vec<&str> = remote_alt.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(
            remote_words,
            vec![
                "Ready", "now.", "Let's", "ship", "this", "on", "Friday.", "Yeah"
            ]
        );
    }

    #[test]
    fn preserves_simultaneous_phrases_differing_in_one_word() {
        for (mic_phrase, remote_phrase) in [
            (["I", "object", "now"], ["I", "agree", "now"]),
            (["we", "cannot", "ship"], ["we", "can", "ship"]),
        ] {
            let mut response = response_from_channels(vec![
                channel_from_words(vec![
                    word(mic_phrase[0], 0.0, 0.2, 0, None),
                    word(mic_phrase[1], 0.2, 0.4, 0, None),
                    word(mic_phrase[2], 0.4, 0.6, 0, None),
                ]),
                channel_from_words(vec![
                    word(remote_phrase[0], 0.0, 0.2, 1, None),
                    word(remote_phrase[1], 0.2, 0.4, 1, None),
                    word(remote_phrase[2], 0.4, 0.6, 1, None),
                ]),
            ]);

            suppress_cross_channel_bleed(&mut response);

            let mic_alt = &response.results.channels[0].alternatives[0];
            let surviving: Vec<&str> = mic_alt.words.iter().map(|w| w.word.as_str()).collect();
            assert_eq!(
                surviving,
                mic_phrase.as_slice(),
                "simultaneous conflicting local phrase must survive intact"
            );
            assert_eq!(mic_alt.transcript, mic_phrase.join(" "));
        }
    }

    #[test]
    fn keeps_immediate_human_repeat_over_closer_echo() {
        let mut response = response_from_channels(vec![
            channel_from_words(vec![
                word("please", 0.02, 0.22, 0, None),
                word("wait", 0.22, 0.42, 0, None),
                word("please", 0.52, 0.72, 0, None),
                word("wait", 0.72, 0.92, 0, None),
            ]),
            channel_from_words(vec![
                word("please", 0.00, 0.20, 1, None),
                word("wait", 0.20, 0.40, 1, None),
            ]),
        ]);

        suppress_cross_channel_bleed(&mut response);

        let mic_alt = &response.results.channels[0].alternatives[0];
        let surviving: Vec<(&str, f64)> = mic_alt
            .words
            .iter()
            .map(|w| (w.word.as_str(), w.start))
            .collect();
        assert_eq!(surviving, vec![("please", 0.52), ("wait", 0.72)]);
        assert_eq!(mic_alt.transcript, "please wait");
    }

    #[test]
    fn suppresses_bleed_in_single_channel_response_tagged_by_word_channel() {
        // Gladia returns a single results.channels[0] vector where words carry
        // channel 0 (mic) vs channel 1 (remote).
        let mut response = response_from_channels(vec![channel_from_words(vec![
            word("Sounds", 0.0, 0.4, 0, Some(0)),
            word("good.", 0.4, 0.8, 0, Some(0)),
            word("Let's", 2.00, 2.30, 1, Some(1)),
            word("Let's", 2.06, 2.34, 0, Some(0)),
            word("ship", 2.30, 2.60, 1, Some(1)),
            word("ship", 2.35, 2.65, 0, Some(0)),
            word("Friday.", 2.60, 3.00, 1, Some(1)),
            word("Friday", 2.66, 3.04, 0, Some(0)),
            word("Yeah.", 5.00, 5.30, 1, Some(1)),
            word("Yeah.", 5.05, 5.35, 0, Some(0)),
        ])]);

        suppress_cross_channel_bleed(&mut response);

        let alt = &response.results.channels[0].alternatives[0];
        let surviving: Vec<(&str, i32, f64, Option<usize>)> = alt
            .words
            .iter()
            .map(|w| (w.word.as_str(), w.channel, w.start, w.speaker))
            .collect();
        assert_eq!(
            surviving,
            vec![
                ("Sounds", 0, 0.0, Some(0)),
                ("good.", 0, 0.4, Some(0)),
                ("Let's", 1, 2.00, Some(1)),
                ("ship", 1, 2.30, Some(1)),
                ("Friday.", 1, 2.60, Some(1)),
                ("Yeah.", 1, 5.00, Some(1)),
                ("Yeah.", 0, 5.05, Some(0)),
            ]
        );
        assert_eq!(
            alt.transcript,
            "Sounds good. Let's ship Friday. Yeah. Yeah."
        );
    }

    #[test]
    fn suppresses_bleed_across_extra_remote_channels_and_out_of_order_words() {
        let mut response = response_from_channels(vec![
            channel_from_words(vec![
                // Out-of-order utterances on channel 0: bleed at 4.0s listed before speech at 1.0s.
                word("check", 4.05, 4.35, 0, None),
                word("that", 4.35, 4.65, 0, None),
                word("my", 1.0, 1.3, 0, None),
                word("turn", 1.3, 1.6, 0, None),
            ]),
            channel_from_words(vec![
                word("different", 1.0, 1.3, 1, Some(0)),
                word("remote", 1.3, 1.6, 1, Some(0)),
            ]),
            channel_from_words(vec![
                word("check", 4.00, 4.30, 2, Some(1)),
                word("that", 4.30, 4.60, 2, Some(1)),
            ]),
        ]);

        suppress_cross_channel_bleed(&mut response);

        let mic_alt = &response.results.channels[0].alternatives[0];
        let surviving: Vec<&str> = mic_alt.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(surviving, vec!["my", "turn"]);
        assert_eq!(mic_alt.transcript, "my turn");
    }

    #[test]
    fn leaves_mono_mixed_capture_and_silent_remote_responses_unchanged() {
        // 1. Plain mono response (channel 0 only).
        let mut mono = response_from_channels(vec![channel_from_words(vec![
            word("hello", 0.0, 0.3, 0, None),
            word("world", 0.3, 0.6, 0, None),
        ])]);
        let mono_before = mono.clone();
        suppress_cross_channel_bleed(&mut mono);
        assert_eq!(mono, mono_before);

        // 2. Single-channel mixed-capture response (channel 0 unlabeled + channel 2 diarized).
        let mut mixed = response_from_channels(vec![channel_from_words(vec![
            word("hello", 0.0, 0.3, 0, None),
            word("world", 0.3, 0.6, 0, None),
            word("hello", 0.05, 0.35, 2, Some(0)),
            word("world", 0.35, 0.65, 2, Some(0)),
        ])]);
        let mixed_before = mixed.clone();
        suppress_cross_channel_bleed(&mut mixed);
        assert_eq!(mixed, mixed_before);

        // 3. Stereo response with empty remote channel (in-person recording).
        let mut in_person = response_from_channels(vec![
            channel_from_words(vec![
                word("in", 0.0, 0.2, 0, None),
                word("person", 0.2, 0.5, 0, None),
            ]),
            channel_from_words(vec![]),
        ]);
        let in_person_before = in_person.clone();
        suppress_cross_channel_bleed(&mut in_person);
        assert_eq!(in_person, in_person_before);
    }
}
