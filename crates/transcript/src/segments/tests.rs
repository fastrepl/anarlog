use crate::types::{
    ChannelProfile, IdentityAssignment, IdentityScope, Segment, SegmentBuilderOptions, SegmentKey,
};
use crate::types::{FinalizedWord, PartialWord, WordState};

use super::build_segments;

fn fw(text: &str, start: i64, end: i64, ch: i32) -> FinalizedWord {
    FinalizedWord {
        id: format!("w-{text}"),
        text: text.to_string(),
        start_ms: start,
        end_ms: end,
        channel: ch,
        state: WordState::Final,
        speaker_index: None,
    }
}

fn fw_si(text: &str, start: i64, end: i64, ch: i32, si: i32) -> FinalizedWord {
    FinalizedWord {
        id: format!("w-{text}"),
        text: text.to_string(),
        start_ms: start,
        end_ms: end,
        channel: ch,
        state: WordState::Final,
        speaker_index: Some(si),
    }
}

fn pw(text: &str, start: i64, end: i64, ch: i32) -> PartialWord {
    PartialWord {
        text: text.to_string(),
        start_ms: start,
        end_ms: end,
        channel: ch,
        speaker_index: None,
    }
}

fn pw_si(text: &str, start: i64, end: i64, ch: i32, si: i32) -> PartialWord {
    PartialWord {
        text: text.to_string(),
        start_ms: start,
        end_ms: end,
        channel: ch,
        speaker_index: Some(si),
    }
}

fn channel_human(human_id: &str, ch: ChannelProfile) -> IdentityAssignment {
    IdentityAssignment {
        human_id: human_id.to_string(),
        scope: IdentityScope::Channel { channel: ch },
    }
}

fn speaker_human(human_id: &str, ch: ChannelProfile, si: i32) -> IdentityAssignment {
    IdentityAssignment {
        human_id: human_id.to_string(),
        scope: IdentityScope::ChannelSpeaker {
            channel: ch,
            speaker_index: si,
        },
    }
}

fn words_human(human_id: &str, word_ids: &[&str]) -> IdentityAssignment {
    IdentityAssignment {
        human_id: human_id.to_string(),
        scope: IdentityScope::Words {
            word_ids: word_ids.iter().map(|id| id.to_string()).collect(),
        },
    }
}

fn key(ch: i32) -> SegmentKey {
    SegmentKey {
        channel: ChannelProfile::from(ch),
        speaker_index: None,
        speaker_human_id: None,
    }
}

fn key_speaker(ch: i32, si: i32) -> SegmentKey {
    SegmentKey {
        channel: ChannelProfile::from(ch),
        speaker_index: Some(si),
        speaker_human_id: None,
    }
}

fn key_speaker_human(ch: i32, si: i32, human_id: &str) -> SegmentKey {
    SegmentKey {
        channel: ChannelProfile::from(ch),
        speaker_index: Some(si),
        speaker_human_id: Some(human_id.to_string()),
    }
}

fn texts(seg: &Segment) -> Vec<&str> {
    seg.words.iter().map(|word| word.text.as_str()).collect()
}

fn is_finals(seg: &Segment) -> Vec<bool> {
    seg.words.iter().map(|word| word.is_final).collect()
}

#[test]
fn empty_input() {
    let result = build_segments(&[], &[], &[], None);
    assert!(result.is_empty());
}

#[test]
fn single_word() {
    let finals = vec![fw("0", 0, 100, 0)];
    let result = build_segments(&finals, &[], &[], None);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["0"]);
    assert_eq!(is_finals(&result[0]), vec![true]);
}

#[test]
fn simple_multi_channel_without_merging() {
    let finals = vec![fw("0", 0, 100, 0)];
    let partials = vec![
        pw("1", 150, 200, 0),
        pw("2", 150, 200, 1),
        pw("3", 210, 260, 1),
    ];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
    assert_eq!(is_finals(&result[0]), vec![true, false]);
    assert_eq!(result[1].key, key(1));
    assert_eq!(texts(&result[1]), vec!["2", "3"]);
}

#[test]
fn interleaves_same_channel_turns() {
    let finals = vec![fw("0", 300, 400, 1)];
    let partials = vec![pw("1", 0, 100, 0), pw("2", 600, 700, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["1"]);
    assert_eq!(result[1].key, key(1));
    assert_eq!(texts(&result[1]), vec!["0"]);
    assert_eq!(result[2].key, key(0));
    assert_eq!(texts(&result[2]), vec!["2"]);
}

#[test]
fn sorted_by_start_ms() {
    let finals = vec![fw("2", 400, 450, 0)];
    let partials = vec![pw("0", 100, 150, 0), pw("1", 250, 300, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 1);
    assert_eq!(texts(&result[0]), vec!["0", "1", "2"]);
}

#[test]
fn does_not_merge_past_max_gap() {
    let finals = vec![
        fw("0", 0, 100, 0),
        fw("2", 2101, 2201, 0),
        fw("1", 150, 200, 1),
    ];
    let opts = SegmentBuilderOptions {
        max_gap_ms: Some(2000),
        min_segment_words: Some(0),
        ..Default::default()
    };
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["0"]);
    assert_eq!(result[1].key, key(1));
    assert_eq!(texts(&result[1]), vec!["1"]);
    assert_eq!(result[2].key, key(0));
    assert_eq!(texts(&result[2]), vec!["2"]);
}

#[test]
fn merges_at_exact_threshold() {
    let finals = vec![fw("0", 0, 100, 0), fw("1", 2100, 2200, 0)];
    let opts = SegmentBuilderOptions {
        max_gap_ms: Some(2000),
        ..Default::default()
    };
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 1);
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
}

#[test]
fn three_distinct_channels() {
    let finals = vec![
        fw("0", 0, 100, 0),
        fw("1", 150, 250, 1),
        fw("2", 300, 400, 2),
    ];
    let result = build_segments(&finals, &[], &[], None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key(0));
    assert_eq!(result[1].key, key(1));
    assert_eq!(result[2].key, key(2));
}

#[test]
fn splits_by_speaker_within_channel() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 150, 250, 0, 1),
        fw_si("2", 300, 400, 0, 0),
    ];
    let result = build_segments(&finals, &[], &[], None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(result[1].key, key_speaker(0, 1));
    assert_eq!(result[2].key, key_speaker(0, 0));
}

#[test]
fn interleaves_short_turns() {
    let finals = vec![
        fw("0", 0, 100, 0),
        fw("1", 150, 200, 1),
        fw("2", 250, 300, 0),
        fw("3", 350, 400, 1),
        fw("4", 450, 500, 0),
    ];
    let result = build_segments(&finals, &[], &[], None);
    assert_eq!(result.len(), 5);
    assert_eq!(result[0].key, key(0));
    assert_eq!(result[1].key, key(1));
    assert_eq!(result[2].key, key(0));
    assert_eq!(result[3].key, key(1));
    assert_eq!(result[4].key, key(0));
}

#[test]
fn propagates_human_id_across_shared_speaker_index() {
    let finals = vec![fw_si("0", 0, 100, 0, 1), fw_si("1", 200, 300, 0, 1)];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 1)];
    let result = build_segments(&finals, &[], &assignments, None);
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].key,
        SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: Some(1),
            speaker_human_id: Some("alice".to_string()),
        }
    );
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
}

#[test]
fn does_not_leak_human_id_across_channels_with_same_speaker_index() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 200, 300, 1, 0),
        fw_si("2", 400, 500, 0, 0),
    ];
    let assignments = vec![
        speaker_human("john", ChannelProfile::DirectMic, 0),
        speaker_human("janet", ChannelProfile::RemoteParty, 0),
    ];
    let result = build_segments(&finals, &[], &assignments, None);

    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("john"));
    assert_eq!(result[1].key.speaker_human_id.as_deref(), Some("janet"));
    assert_eq!(result[2].key.speaker_human_id.as_deref(), Some("john"));
}

#[test]
fn partial_word_inherits_previous_segment_key() {
    let finals = vec![fw("0", 0, 90, 0)];
    let partials = vec![pw("1", 140, 220, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
    assert_eq!(is_finals(&result[0]), vec![true, false]);
}

#[test]
fn partial_with_intermittent_speaker_hint_stays_in_previous_segment() {
    let finals = vec![fw_si("0", 0, 100, 0, 0)];
    let partials = vec![pw("1", 150, 250, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
}

#[test]
fn places_partial_words_after_interleaving() {
    let finals = vec![fw("0", 0, 100, 0), fw("1", 150, 220, 1)];
    let partials = vec![pw("2", 230, 300, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key(0));
    assert_eq!(texts(&result[0]), vec!["0"]);
    assert_eq!(result[1].key, key(1));
    assert_eq!(texts(&result[1]), vec!["1"]);
    assert_eq!(result[2].key, key(0));
    assert_eq!(texts(&result[2]), vec!["2"]);
    assert_eq!(is_finals(&result[2]), vec![false]);
}

#[test]
fn custom_max_gap_ms() {
    let finals = vec![
        fw("0", 0, 100, 0),
        fw("1", 500, 600, 0),
        fw("2", 1700, 1800, 0),
    ];
    let opts = SegmentBuilderOptions {
        max_gap_ms: Some(1000),
        ..Default::default()
    };
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 2);
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
    assert_eq!(texts(&result[1]), vec!["2"]);
}

#[test]
fn partial_words_inherit_speaker_index_across_channels() {
    let finals = vec![fw_si("0", 0, 100, 0, 0), fw_si("1", 150, 250, 1, 1)];
    let partials = vec![pw("2", 300, 400, 0), pw("3", 450, 550, 1)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 4);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(result[1].key, key_speaker(1, 1));
    assert_eq!(result[2].key, key_speaker(0, 0));
    assert_eq!(result[3].key, key_speaker(1, 1));
}

#[test]
fn overlapping_channels_keep_each_speakers_words_together() {
    let finals = vec![
        fw_si("I", 0, 100, 0, 0),
        fw_si("That", 50, 150, 1, 0),
        fw_si("agree", 200, 300, 0, 0),
        fw_si("works", 250, 350, 1, 0),
    ];
    let partials = vec![pw_si("too", 400, 500, 0, 0), pw_si("well", 450, 550, 1, 0)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(result[1].key, key_speaker(1, 0));
    assert_eq!(texts(&result[0]), vec!["I", "agree", "too"]);
    assert_eq!(texts(&result[1]), vec!["That", "works", "well"]);
    assert_eq!(is_finals(&result[0]), vec![true, true, false]);
    assert_eq!(is_finals(&result[1]), vec![true, true, false]);
    for word in &finals {
        let rendered = result
            .iter()
            .flat_map(|segment| &segment.words)
            .find(|rendered| rendered.id.as_deref() == Some(word.id.as_str()))
            .unwrap();
        assert_eq!(
            (rendered.start_ms, rendered.end_ms),
            (word.start_ms, word.end_ms)
        );
    }
}

#[test]
fn overlapping_same_channel_words_use_the_furthest_end() {
    let words = vec![
        fw_si("mic-long", 0, 400, 0, 0),
        fw_si("mic-short", 100, 150, 0, 0),
        fw_si("remote", 200, 500, 1, 0),
        fw_si("mic-return", 350, 450, 0, 0),
    ];
    let result = build_segments(&words, &[], &[], None);
    assert_eq!(
        result.iter().map(texts).collect::<Vec<_>>(),
        vec![vec!["mic-long", "mic-short", "mic-return"], vec!["remote"]]
    );
}

#[test]
fn completed_intervening_turns_do_not_join_separate_speech() {
    for (remote_speaker, expected) in [
        (
            0,
            vec![
                vec!["mic-first"],
                vec!["remote-first", "remote-last"],
                vec!["mic-return"],
            ],
        ),
        (
            1,
            vec![
                vec!["mic-first"],
                vec!["remote-first"],
                vec!["remote-last"],
                vec!["mic-return"],
            ],
        ),
    ] {
        let words = vec![
            fw_si("mic-first", 0, 100, 0, 0),
            fw_si("remote-first", 50, 150, 1, 0),
            fw_si("remote-last", 200, 300, 1, remote_speaker),
            fw_si("mic-return", 350, 450, 0, 0),
        ];
        let result = build_segments(&words, &[], &[], None);
        assert_eq!(
            result.iter().map(texts).collect::<Vec<_>>(),
            expected,
            "remote speaker {remote_speaker}"
        );
        assert_eq!(result.last().unwrap().key, key_speaker(0, 0));
    }
}

#[test]
fn completed_word_in_earlier_overlapping_block_starts_new_turn() {
    let words = vec![
        fw_si("mic-first", 0, 100, 0, 0),
        fw_si("remote-first", 50, 150, 1, 0),
        fw_si("mic-second", 200, 300, 0, 0),
        fw_si("remote-second", 350, 450, 1, 0),
    ];
    let result = build_segments(&words, &[], &[], None);
    assert_eq!(
        result.iter().map(texts).collect::<Vec<_>>(),
        vec![
            vec!["mic-first", "mic-second"],
            vec!["remote-first"],
            vec!["remote-second"],
        ]
    );
    assert_eq!(result[2].key, key_speaker(1, 0));
}

#[test]
fn speech_starting_in_a_pause_keeps_the_returning_turn_separate() {
    for leading_overlap in [false, true] {
        let mut words = vec![fw_si("mic-first", 0, 100, 0, 0)];
        if leading_overlap {
            words.push(fw_si("remote-first", 50, 150, 1, 0));
        }
        words.extend([
            fw_si("remote", 150, 400, 1, 1),
            fw_si("mic-return", 200, 300, 0, 0),
        ]);
        let result = build_segments(&words, &[], &[], None);
        let expected: Vec<_> = words.iter().map(|word| vec![word.text.as_str()]).collect();
        assert_eq!(
            result.iter().map(texts).collect::<Vec<_>>(),
            expected,
            "leading overlap {leading_overlap}"
        );
    }
}

#[test]
fn auto_assign_based_on_provider_speaker_index() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 100, 200, 1, 1),
        fw_si("2", 200, 300, 0, 0),
    ];
    let result = build_segments(&finals, &[], &[], None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(result[1].key, key_speaker(1, 1));
    assert_eq!(result[2].key, key_speaker(0, 0));
}

#[test]
fn word_assignment_overrides_only_selected_words() {
    let finals = vec![
        fw_si("0", 0, 100, 1, 2),
        fw_si("1", 100, 200, 1, 2),
        fw_si("2", 200, 300, 1, 2),
        fw_si("3", 300, 400, 1, 2),
    ];
    let assignments = vec![
        speaker_human("alice", ChannelProfile::RemoteParty, 2),
        words_human("bob", &["w-1", "w-2"]),
    ];

    let result = build_segments(&finals, &[], &assignments, None);

    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key, key_speaker_human(1, 2, "alice"));
    assert_eq!(texts(&result[0]), vec!["0"]);
    assert_eq!(result[1].key, key_speaker_human(1, 2, "bob"));
    assert_eq!(texts(&result[1]), vec!["1", "2"]);
    assert_eq!(result[2].key, key_speaker_human(1, 2, "alice"));
    assert_eq!(texts(&result[2]), vec!["3"]);
}

#[test]
fn handles_partial_only_stream_with_speaker_and_assignment() {
    let partials = vec![pw_si("0", 0, 80, 0, 3), pw("1", 120, 200, 0)];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 3)];
    let result = build_segments(&[], &partials, &assignments, None);
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].key,
        SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: Some(3),
            speaker_human_id: Some("alice".to_string()),
        }
    );
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
    assert_eq!(is_finals(&result[0]), vec![false, false]);
}

#[test]
fn propagates_direct_mic_channel_identity_forward() {
    let finals = vec![
        fw("0", 0, 100, 0),
        fw("1", 200, 300, 0),
        fw("2", 1200, 1300, 1),
        fw("3", 1500, 1600, 1),
        fw("4", 2601, 2701, 0),
    ];
    let assignments = vec![channel_human("carol", ChannelProfile::DirectMic)];
    let result = build_segments(&finals, &[], &assignments, None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("carol"));
    assert_eq!(result[1].key, key(1));
    assert_eq!(result[2].key.speaker_human_id.as_deref(), Some("carol"));
}

#[test]
fn applies_direct_mic_channel_identity_to_provider_speakers() {
    let finals = vec![fw_si("0", 0, 100, 0, 2)];
    let assignments = vec![channel_human("self", ChannelProfile::DirectMic)];
    let opts = SegmentBuilderOptions {
        complete_channels: Some(vec![ChannelProfile::DirectMic]),
        ..Default::default()
    };

    let result = build_segments(&finals, &[], &assignments, Some(&opts));

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key, key_speaker_human(0, 2, "self"));
}

#[test]
fn propagates_remote_party_identity_when_channel_marked_complete() {
    let finals = vec![fw("0", 0, 100, 1), fw("1", 200, 300, 1)];
    let assignments = vec![channel_human("remote", ChannelProfile::RemoteParty)];
    let opts = SegmentBuilderOptions {
        complete_channels: Some(vec![ChannelProfile::DirectMic, ChannelProfile::RemoteParty]),
        ..Default::default()
    };
    let result = build_segments(&finals, &[], &assignments, Some(&opts));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("remote"));
}

fn isolated_opts(start: i64, end: i64) -> SegmentBuilderOptions {
    SegmentBuilderOptions {
        isolated_mic_ranges: Some(vec![(start, end)]),
        ..Default::default()
    }
}

#[test]
fn indexless_words_inherit_the_only_channel_human_while_isolated() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 200, 300, 0, 1),
        fw("2", 1200, 1300, 0),
    ];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 0)];
    let result = build_segments(&finals, &[], &assignments, Some(&isolated_opts(1000, 2000)));
    assert_eq!(result.len(), 2);
    assert_eq!(
        result
            .iter()
            .find(|segment| segment.key.speaker_human_id.as_deref() == Some("alice"))
            .map(|segment| texts(segment)),
        Some(vec!["0", "2"])
    );
    assert!(
        result
            .iter()
            .any(|segment| segment.key == key_speaker(0, 1))
    );
}

#[test]
fn indexless_words_stay_unnamed_outside_isolated_ranges() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 200, 300, 0, 1),
        fw("2", 1200, 1300, 0),
    ];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 0)];
    for options in [None, Some(isolated_opts(400, 1000))] {
        let result = build_segments(&finals, &[], &assignments, options.as_ref());
        assert_eq!(result.len(), 3);
        assert!(
            result
                .iter()
                .any(|segment| segment.key == key_speaker_human(0, 0, "alice"))
        );
        assert!(
            result
                .iter()
                .any(|segment| segment.key == key_speaker(0, 1))
        );
        assert!(result.iter().any(|segment| segment.key == key(0)));
    }
}

#[test]
fn indexless_words_spanning_a_range_boundary_stay_unnamed() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw("1", 900, 1100, 0),
        fw("2", 1200, 1300, 0),
    ];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 0)];
    let result = build_segments(&finals, &[], &assignments, Some(&isolated_opts(400, 1000)));
    assert_eq!(
        result
            .iter()
            .filter(|segment| segment.key.speaker_human_id.as_deref() == Some("alice"))
            .flat_map(|segment| texts(segment))
            .collect::<Vec<_>>(),
        vec!["0"]
    );
}

#[test]
fn zero_duration_word_at_range_end_stays_unnamed() {
    let finals = vec![fw_si("0", 0, 100, 0, 0), fw("1", 1000, 1000, 0)];
    let assignments = vec![speaker_human("alice", ChannelProfile::DirectMic, 0)];
    let result = build_segments(&finals, &[], &assignments, Some(&isolated_opts(0, 1000)));
    assert_eq!(
        result
            .iter()
            .filter(|segment| segment.key.speaker_human_id.as_deref() == Some("alice"))
            .flat_map(|segment| texts(segment))
            .collect::<Vec<_>>(),
        vec!["0"]
    );
}

#[test]
fn indexless_words_stay_unnamed_with_multiple_channel_humans() {
    let finals = vec![
        fw_si("0", 0, 100, 0, 0),
        fw_si("1", 200, 300, 0, 1),
        fw("2", 1200, 1300, 0),
    ];
    let assignments = vec![
        speaker_human("alice", ChannelProfile::DirectMic, 0),
        speaker_human("bob", ChannelProfile::DirectMic, 1),
    ];
    let result = build_segments(&finals, &[], &assignments, Some(&isolated_opts(0, 5000)));
    assert_eq!(result.len(), 3);
    assert!(
        result
            .iter()
            .any(|segment| segment.key == key_speaker_human(0, 0, "alice"))
    );
    assert!(
        result
            .iter()
            .any(|segment| segment.key == key_speaker_human(0, 1, "bob"))
    );
    assert!(result.iter().any(|segment| segment.key == key(0)));
}

#[test]
fn channel_defaults_do_not_identify_speakers_on_incomplete_channels() {
    for channel in [ChannelProfile::RemoteParty, ChannelProfile::MixedCapture] {
        let finals = vec![
            fw_si("0", 0, 100, channel as i32, 0),
            fw_si("1", 200, 300, channel as i32, 1),
        ];
        let assignments = vec![channel_human("alice", channel)];
        let result = build_segments(&finals, &[], &assignments, None);

        assert_eq!(result.len(), 2);
        assert!(
            result
                .iter()
                .all(|segment| segment.key.speaker_human_id.is_none())
        );
        assert_eq!(texts(&result[0]), vec!["0"]);
        assert_eq!(texts(&result[1]), vec!["1"]);
    }
}

#[test]
fn word_assignments_do_not_become_speaker_or_channel_defaults() {
    for channel in [0, 1, 2] {
        for speaker_index in [None, Some(0)] {
            let finals = (0..3)
                .map(|index| FinalizedWord {
                    speaker_index,
                    ..fw(&index.to_string(), index * 100, index * 100 + 100, channel)
                })
                .collect::<Vec<_>>();
            let result = build_segments(&finals, &[], &[words_human("alice", &["w-1"])], None);

            for segment in &result {
                for word in &segment.words {
                    assert_eq!(
                        segment.key.speaker_human_id.as_deref(),
                        (word.id.as_deref() == Some("w-1")).then_some("alice"),
                        "channel={channel}, speaker_index={speaker_index:?}, word={:?}",
                        word.id
                    );
                }
            }
            assert_eq!(
                result
                    .iter()
                    .map(|segment| segment.words.len())
                    .sum::<usize>(),
                3
            );
        }
    }
}

#[test]
fn word_assignment_still_labels_the_trailing_partial() {
    let finals = vec![fw_si("0", 0, 100, 2, 0)];
    let partials = vec![pw("1", 100, 200, 2)];
    let result = build_segments(&finals, &partials, &[words_human("alice", &["w-0"])], None);

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("alice"));
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
}

#[test]
fn partial_word_ignores_its_own_runtime_hint_and_keeps_previous_segment_key() {
    let finals = vec![fw_si("0", 0, 100, 0, 0)];
    let partials = vec![pw_si("1", 150, 250, 0, 1)];
    let result = build_segments(&finals, &partials, &[], None);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key, key_speaker(0, 0));
    assert_eq!(texts(&result[0]), vec!["0", "1"]);
}

#[test]
fn consolidates_rapid_crosstalk_micro_segments() {
    let finals = vec![
        fw("alright", 78000, 84000, 1),
        fw("mean", 84000, 84500, 0),
        fw("but", 85000, 85200, 1),
        fw("look", 85200, 85400, 0),
        fw("yeah", 85400, 85500, 1),
        fw("everyone", 85500, 86000, 0),
        fw("knows", 86000, 86500, 0),
        fw("the", 86500, 87000, 0),
        fw("truth", 87000, 105000, 0),
    ];
    let opts = SegmentBuilderOptions::default();
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].key, key(1));
    assert_eq!(texts(&result[0]), vec!["alright", "but", "yeah"]);
    assert_eq!(result[1].key, key(0));
    assert_eq!(
        texts(&result[1]),
        vec!["mean", "look", "everyone", "knows", "the", "truth"]
    );
}

#[test]
fn no_consolidation_when_segment_duration_exceeds_threshold() {
    let finals = vec![
        fw("hello", 0, 2500, 0),
        fw("ok", 3000, 3200, 1),
        fw("world", 3300, 5800, 0),
    ];
    let opts = SegmentBuilderOptions::default();
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 3);
}

#[test]
fn no_consolidation_when_disabled() {
    let finals = vec![
        fw("a", 0, 100, 0),
        fw("b", 150, 200, 1),
        fw("c", 250, 300, 0),
    ];
    let opts = SegmentBuilderOptions {
        min_segment_words: Some(0),
        ..Default::default()
    };
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 3);
}

#[test]
fn micro_segment_not_absorbed_across_long_segment() {
    let finals = vec![
        fw("hi", 0, 100, 0),
        fw("this", 200, 300, 1),
        fw("is", 300, 400, 1),
        fw("a", 400, 500, 1),
        fw("long", 500, 600, 1),
        fw("turn", 600, 3000, 1),
        fw("ok", 3100, 3200, 0),
    ];
    let opts = SegmentBuilderOptions::default();
    let result = build_segments(&finals, &[], &[], Some(&opts));
    assert_eq!(result.len(), 3);
    assert_eq!(texts(&result[0]), vec!["hi"]);
    assert_eq!(texts(&result[2]), vec!["ok"]);
}

#[test]
fn merges_adjacent_same_human_across_speaker_indexes() {
    let finals = vec![
        fw_si("0", 0, 100, 2, 0),
        fw_si("1", 150, 250, 2, 1),
        fw_si("2", 400, 500, 2, 0),
    ];
    let assignments = vec![words_human("alice", &["w-0", "w-1", "w-2"])];
    let result = build_segments(&finals, &[], &assignments, None);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("alice"));
    assert_eq!(texts(&result[0]), vec!["0", "1", "2"]);
}

#[test]
fn does_not_merge_same_human_across_another_speaker() {
    let finals = vec![
        fw_si("0", 0, 100, 2, 0),
        fw_si("1", 150, 250, 2, 1),
        fw_si("2", 400, 500, 2, 0),
    ];
    let assignments = vec![
        words_human("alice", &["w-0", "w-2"]),
        words_human("bob", &["w-1"]),
    ];
    let result = build_segments(&finals, &[], &assignments, None);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].key.speaker_human_id.as_deref(), Some("alice"));
    assert_eq!(result[1].key.speaker_human_id.as_deref(), Some("bob"));
    assert_eq!(result[2].key.speaker_human_id.as_deref(), Some("alice"));
}
