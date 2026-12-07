use std::collections::HashMap;

use crate::types::{ChannelProfile, Segment, SegmentBuilderOptions, SegmentKey, SegmentWord};

use super::model::{ProtoSegment, ResolvedWordFrame, SpeakerIdentity, SpeakerState};
use super::speakers::assign_complete_channel_human_id;

pub(super) fn collect_segments(
    frames: Vec<ResolvedWordFrame>,
    options: Option<&SegmentBuilderOptions>,
) -> Vec<ProtoSegment> {
    let max_gap_ms = options.and_then(|opts| opts.max_gap_ms).unwrap_or(3000);
    let mut segments: Vec<ProtoSegment> = Vec::new();
    let mut segment_end_ms: Vec<i64> = Vec::new();
    let mut last_segment_by_channel: HashMap<ChannelProfile, usize> = HashMap::new();

    for frame in frames {
        let key = determine_key(&frame, &segments, &last_segment_by_channel);

        let merge_index = last_segment_by_channel
            .get(&key.channel)
            .copied()
            .filter(|&index| {
                let last = &segments[index];
                let last_end = segment_end_ms[index];
                if last.key != key || frame.word.start_ms - last_end > max_gap_ms {
                    return false;
                }
                // Continue only past overlapping turns with no complete word inside this pause.
                segments[index + 1..].iter().all(|segment| {
                    segment
                        .words
                        .first()
                        .is_some_and(|word| word.word.start_ms < last_end)
                }) && !has_complete_word_in_pause(&segments, index, last_end, frame.word.start_ms)
            });

        if let Some(index) = merge_index {
            segment_end_ms[index] = segment_end_ms[index].max(frame.word.end_ms);
            segments[index].words.push(frame);
            continue;
        }

        let channel = key.channel;
        segment_end_ms.push(frame.word.end_ms);
        segments.push(ProtoSegment {
            key,
            words: vec![frame],
        });
        last_segment_by_channel.insert(channel, segments.len() - 1);
    }

    segments
}

pub(super) fn propagate_identity(segments: &mut Vec<ProtoSegment>, speaker_state: &SpeakerState) {
    let mut write_index = 0;
    let mut last_kept_idx: Option<usize> = None;

    for read_index in 0..segments.len() {
        assign_complete_channel_human_id(&mut segments[read_index], speaker_state);

        let should_merge = last_kept_idx.is_some_and(|kept_index| {
            should_merge_adjacent_keys(&segments[kept_index].key, &segments[read_index].key)
                && !segments[kept_index]
                    .words
                    .iter()
                    .map(|word| word.word.end_ms)
                    .max()
                    .zip(
                        segments[read_index]
                            .words
                            .first()
                            .map(|word| word.word.start_ms),
                    )
                    .is_some_and(|(kept_end, next_start)| {
                        has_complete_word_in_pause(
                            &segments[..write_index],
                            kept_index,
                            kept_end,
                            next_start,
                        )
                    })
        });

        if should_merge {
            let words = std::mem::take(&mut segments[read_index].words);
            if let Some(kept_index) = last_kept_idx {
                segments[kept_index].words.extend(words);
            }
            continue;
        }

        if write_index != read_index {
            segments.swap(write_index, read_index);
        }
        last_kept_idx = Some(write_index);
        write_index += 1;
    }

    segments.truncate(write_index);
}

fn has_complete_word_in_pause(
    segments: &[ProtoSegment],
    skip_index: usize,
    pause_start: i64,
    pause_end: i64,
) -> bool {
    if pause_start > pause_end {
        return false;
    }
    segments.iter().enumerate().any(|(index, segment)| {
        if index == skip_index {
            return false;
        }
        let start = segment
            .words
            .partition_point(|word| word.word.start_ms < pause_start);
        segment.words[start..]
            .iter()
            .any(|word| word.word.end_ms <= pause_end)
    })
}

pub(super) fn finalize_segments(proto_segments: Vec<ProtoSegment>) -> Vec<Segment> {
    proto_segments
        .into_iter()
        .map(|segment| Segment {
            key: segment.key,
            words: segment
                .words
                .into_iter()
                .map(|frame| SegmentWord {
                    text: frame.word.text,
                    start_ms: frame.word.start_ms,
                    end_ms: frame.word.end_ms,
                    channel: frame.word.channel,
                    is_final: frame.word.is_final,
                    id: frame.word.id,
                })
                .collect(),
        })
        .collect()
}

fn determine_key(
    frame: &ResolvedWordFrame,
    segments: &[ProtoSegment],
    last_segment_by_channel: &HashMap<ChannelProfile, usize>,
) -> SegmentKey {
    if !frame.word.is_final
        && let Some(&index) = last_segment_by_channel.get(&frame.word.channel)
    {
        return segments[index].key.clone();
    }

    create_segment_key(frame.word.channel, frame.identity.as_ref())
}

pub(super) fn consolidate_micro_segments(
    segments: &mut Vec<ProtoSegment>,
    options: Option<&SegmentBuilderOptions>,
) {
    let min_words = options.and_then(|o| o.min_segment_words).unwrap_or(0);
    let min_ms = options.and_then(|o| o.min_segment_ms).unwrap_or(0);

    if min_words == 0 || min_ms == 0 || segments.len() < 3 {
        return;
    }

    let is_micro = |seg: &ProtoSegment| -> bool {
        let word_count = seg.words.len();
        if word_count >= min_words {
            return false;
        }
        let duration = seg.words.last().map(|w| w.word.end_ms).unwrap_or(0)
            - seg.words.first().map(|w| w.word.start_ms).unwrap_or(0);
        duration < min_ms
    };

    let mut absorbed = vec![false; segments.len()];

    for i in 0..segments.len() {
        if absorbed[i] || !is_micro(&segments[i]) {
            continue;
        }

        let mut target = None;

        for j in (0..i).rev() {
            if absorbed[j] {
                continue;
            }
            if segments[j].key == segments[i].key {
                target = Some(j);
                break;
            }
            if !is_micro(&segments[j]) {
                break;
            }
        }

        if target.is_none() {
            for j in (i + 1)..segments.len() {
                if absorbed[j] {
                    continue;
                }
                if segments[j].key == segments[i].key {
                    target = Some(j);
                    break;
                }
                if !is_micro(&segments[j]) {
                    break;
                }
            }
        }

        if let Some(t) = target {
            let words = std::mem::take(&mut segments[i].words);
            if t > i {
                let mut combined = words;
                combined.append(&mut segments[t].words);
                segments[t].words = combined;
            } else {
                segments[t].words.extend(words);
            }
            absorbed[i] = true;
        }
    }

    let mut write = 0;
    for (read, &is_absorbed) in absorbed.iter().enumerate() {
        if !is_absorbed {
            if write != read {
                segments.swap(write, read);
            }
            write += 1;
        }
    }
    segments.truncate(write);
}

fn create_segment_key(channel: ChannelProfile, identity: Option<&SpeakerIdentity>) -> SegmentKey {
    SegmentKey {
        channel,
        speaker_index: identity.and_then(|value| value.speaker_index),
        speaker_human_id: identity.and_then(|value| value.human_id.clone()),
    }
}

fn should_merge_adjacent_keys(last: &SegmentKey, next: &SegmentKey) -> bool {
    if last.channel != next.channel {
        return false;
    }

    if let (Some(last_human), Some(next_human)) = (&last.speaker_human_id, &next.speaker_human_id)
        && last_human == next_human
    {
        return true;
    }

    last == next && next.has_speaker_identity()
}
