use std::collections::HashMap;

use crate::{
    ChannelProfile, FinalizedWord, IdentityAssignment, SegmentKey, SegmentWord,
    SpeakerLabelContext, SpeakerLabeler, WordState, build_segments, render_speaker_label,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RenderTranscriptWordInput {
    pub id: String,
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub channel: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_index: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic_timing: Option<SyntheticTiming>,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct SyntheticTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_start_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RenderTranscriptHuman {
    pub human_id: String,
    pub name: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RenderTranscriptInput {
    pub started_at: Option<i64>,
    pub words: Vec<RenderTranscriptWordInput>,
    pub assignments: Vec<IdentityAssignment>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RenderTranscriptRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_context: Option<crate::SpeakerContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Vec<RenderedTranscriptSegment>>,
    pub transcripts: Vec<RenderTranscriptInput>,
    pub participant_human_ids: Vec<String>,
    pub self_human_id: Option<String>,
    pub humans: Vec<RenderTranscriptHuman>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct RenderedTranscriptSegment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional_speaker: Option<crate::ProvisionalSpeakerLabel>,
    pub id: String,
    pub key: SegmentKey,
    pub speaker_label: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub words: Vec<SegmentWord>,
}

pub fn render_transcript_segments(
    request: RenderTranscriptRequest,
) -> Vec<RenderedTranscriptSegment> {
    crate::synthetic_render::render_segments(request)
}

pub(crate) fn render_transcript_segments_ungrouped(
    request: RenderTranscriptRequest,
) -> Vec<RenderedTranscriptSegment> {
    let RenderTranscriptRequest {
        transcripts,
        participant_human_ids: _,
        self_human_id,
        humans,
        speaker_context,
        preview,
    } = request;

    let base_started_at = earliest_started_at(&transcripts);
    let call_self_human_id = call_self_human_id(
        &transcripts,
        speaker_context.is_none(),
        self_human_id.as_deref(),
    );
    let transcript_starts: Vec<i64> = transcripts
        .iter()
        .filter_map(|transcript| transcript.started_at)
        .collect();
    if let Some(mut segments) = preview {
        for segment in &mut segments {
            if let Some(id) = &segment.key.speaker_human_id {
                // Unnamed humans are not in `humans` (name <> '' filter) — a
                // raw UUID is never a good label, so fall back the way
                // `resolve_speaker` does for the local user.
                segment.speaker_label = humans
                    .iter()
                    .find(|human| &human.human_id == id)
                    .map(|human| human.name.trim())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if self_human_id.as_deref() == Some(id.as_str()) {
                            "You".to_string()
                        } else {
                            id.clone()
                        }
                    });
            }
        }
        return match speaker_context {
            Some(context) => context.label_segments(
                segments,
                base_started_at,
                &transcript_starts,
                self_human_id.as_deref(),
                &humans,
            ),
            None => segments,
        };
    }

    let mut all_segments = Vec::new();

    for transcript in transcripts {
        let offset = transcript
            .started_at
            .map(|started_at| started_at - base_started_at)
            .unwrap_or(0);

        let (words, assignments) =
            offset_transcript_data(transcript.words, transcript.assignments, offset);
        let segment_options = if let Some(context) = speaker_context.as_ref() {
            let mut options = crate::segment_options_for_assignments(&assignments);
            // Call-evidence changes split context intervals even while isolation
            // holds; coalesce overlapping or contiguous isolated ranges so a word
            // straddling that boundary is still inside a verified isolated period.
            let mut isolated_ranges: Vec<(i64, i64)> = context
                .intervals
                .iter()
                // `resolve_speaker` refuses self-labeling on shared mics; the
                // range fallback must honor the same guard or index-less room
                // speech would permanently inherit the owner.
                .filter(|interval| {
                    interval.mic_isolated == Some(true) && !interval.shared_microphone
                })
                .map(|interval| {
                    (
                        interval.start_ms - base_started_at,
                        interval.end_ms - base_started_at,
                    )
                })
                .collect();
            isolated_ranges.sort_unstable();
            let mut coalesced: Vec<(i64, i64)> = Vec::with_capacity(isolated_ranges.len());
            for (start, end) in isolated_ranges {
                match coalesced.last_mut() {
                    Some((_, prev_end)) if start <= *prev_end => {
                        *prev_end = (*prev_end).max(end);
                    }
                    _ => coalesced.push((start, end)),
                }
            }
            options.isolated_mic_ranges = Some(coalesced);
            // Verified isolated intervals carry only the local voice, matching
            // the live engine's `isolated_mic_human` fallback; without it an
            // index-less word would inherit a guest's channel-level assignment.
            options.isolated_mic_human = self_human_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            options
        } else {
            // A channel identifies an audio source, not a person. Old mobile
            // recordings have no capture context and can contain several voices.
            crate::segment_options_for_assignments(&assignments)
        };

        let segments = build_segments(&words, &[], &assignments, Some(&segment_options));
        all_segments.extend(segments);
    }

    all_segments.sort_by_key(|seg| seg.words.first().map(|w| w.start_ms).unwrap_or(i64::MAX));

    // In a call the microphone carries only the local user, so its unassigned speech is
    // labeled as them. Keys stay unassigned, so speaker assignment works as before.
    let ctx = SpeakerLabelContext {
        self_human_id: call_self_human_id,
        human_name_by_id: humans
            .iter()
            .cloned()
            .map(|human| (human.human_id, human.name))
            .collect::<HashMap<_, _>>(),
    };
    let mut labeler = SpeakerLabeler::from_segments(&all_segments, Some(&ctx), None);

    let segments = all_segments
        .into_iter()
        .filter_map(|segment| {
            let words = normalize_rendered_segment_words(segment.words);
            let first = words.first()?;
            let last = words.last()?;
            let text = words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<String>()
                .trim()
                .to_string();
            if text.is_empty() {
                return None;
            }

            Some(RenderedTranscriptSegment {
                provisional_speaker: None,
                id: stable_segment_id(&segment.key, &words),
                speaker_label: render_speaker_label(&segment.key, Some(&ctx), Some(&mut labeler)),
                start_ms: first.start_ms,
                end_ms: last.end_ms,
                text,
                words,
                key: segment.key,
            })
        })
        .collect();
    match speaker_context {
        Some(context) => context.label_segments(
            segments,
            base_started_at,
            &transcript_starts,
            self_human_id.as_deref(),
            &humans,
        ),
        None => segments,
    }
}

/// A recording with both a microphone and a system-audio channel is a call, where the
/// microphone carries only the local user. A microphone-only recording can hold several people
/// in one room and keeps its diarized "Speaker N" labels; recordings with capture context are
/// labeled by `SpeakerContext` instead.
fn call_self_human_id(
    transcripts: &[RenderTranscriptInput],
    without_capture_context: bool,
    self_human_id: Option<&str>,
) -> Option<String> {
    let self_human_id = self_human_id.filter(|id| !id.trim().is_empty())?;
    if !without_capture_context {
        return None;
    }
    let has_channel = |profile: ChannelProfile| {
        transcripts
            .iter()
            .flat_map(|transcript| &transcript.words)
            .any(|word| ChannelProfile::from(word.channel) == profile)
    };
    (has_channel(ChannelProfile::DirectMic) && has_channel(ChannelProfile::RemoteParty))
        .then(|| self_human_id.to_owned())
}

fn offset_transcript_data(
    raw_words: Vec<RenderTranscriptWordInput>,
    assignments: Vec<IdentityAssignment>,
    time_offset: i64,
) -> (Vec<FinalizedWord>, Vec<IdentityAssignment>) {
    let words: Vec<FinalizedWord> = raw_words
        .into_iter()
        .map(|w| FinalizedWord {
            id: w.id,
            text: w.text,
            start_ms: w.start_ms + time_offset,
            end_ms: w.end_ms + time_offset,
            channel: w.channel,
            state: WordState::Final,
            speaker_index: w.speaker_index,
        })
        .collect();

    (words, assignments)
}

fn earliest_started_at(transcripts: &[RenderTranscriptInput]) -> i64 {
    transcripts
        .iter()
        .filter_map(|transcript| transcript.started_at)
        .min()
        .unwrap_or(0)
}

pub fn normalize_rendered_segment_words(words: Vec<SegmentWord>) -> Vec<SegmentWord> {
    words
        .into_iter()
        .enumerate()
        .map(|(index, mut word)| {
            word.text = normalized_rendered_word_text(&word.text, index == 0);
            word
        })
        .collect()
}

pub fn stable_segment_id(key: &SegmentKey, words: &[SegmentWord]) -> String {
    let first_anchor = words
        .first()
        .map(|word| {
            word.id
                .clone()
                .unwrap_or_else(|| format!("start:{}", word.start_ms))
        })
        .unwrap_or_else(|| "none".to_string());
    let last_anchor = words
        .last()
        .map(|word| {
            word.id
                .clone()
                .unwrap_or_else(|| format!("end:{}", word.end_ms))
        })
        .unwrap_or_else(|| "none".to_string());

    format!(
        "{}:{}:{}:{}:{}",
        key.channel as i32,
        key.speaker_index
            .map(|value| value.to_string())
            .unwrap_or_else(|| "none".to_string()),
        key.speaker_human_id.as_deref().unwrap_or("none"),
        first_anchor,
        last_anchor
    )
}

fn normalized_rendered_word_text(text: &str, is_first_word: bool) -> String {
    let trimmed_start = text.trim_start();
    if trimmed_start.is_empty() {
        return text.to_string();
    }

    if is_first_word {
        return trimmed_start.to_string();
    }

    if text.starts_with(' ') {
        return text.to_string();
    }

    if trimmed_start.starts_with(|c: char| ",.;:!?)}]'".contains(c)) {
        return trimmed_start.to_string();
    }

    format!(" {trimmed_start}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChannelProfile, IdentityScope};

    fn word(
        id: &str,
        text: &str,
        start_ms: i64,
        end_ms: i64,
        channel: i32,
    ) -> RenderTranscriptWordInput {
        RenderTranscriptWordInput {
            id: id.to_string(),
            text: text.to_string(),
            start_ms,
            end_ms,
            channel,
            speaker_index: None,
            synthetic_timing: None,
        }
    }

    fn word_si(
        id: &str,
        text: &str,
        start_ms: i64,
        end_ms: i64,
        channel: i32,
        speaker_index: i32,
    ) -> RenderTranscriptWordInput {
        RenderTranscriptWordInput {
            id: id.to_string(),
            text: text.to_string(),
            start_ms,
            end_ms,
            channel,
            speaker_index: Some(speaker_index),
            synthetic_timing: None,
        }
    }

    fn channel_assignment(human_id: &str, channel: ChannelProfile) -> IdentityAssignment {
        IdentityAssignment {
            human_id: human_id.to_string(),
            scope: IdentityScope::Channel { channel },
        }
    }

    fn speaker_assignment(
        human_id: &str,
        channel: ChannelProfile,
        speaker_index: i32,
    ) -> IdentityAssignment {
        IdentityAssignment {
            human_id: human_id.to_string(),
            scope: IdentityScope::ChannelSpeaker {
                channel,
                speaker_index,
            },
        }
    }

    #[test]
    fn renders_segments_with_explicit_labels() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word("w1", " hello", 0, 100, 0),
                    word("w2", " world", 120, 240, 1),
                ],
                assignments: vec![
                    channel_assignment("human-1", ChannelProfile::DirectMic),
                    channel_assignment("human-2", ChannelProfile::RemoteParty),
                ],
            }],
            participant_human_ids: vec!["human-1".to_string(), "human-2".to_string()],
            self_human_id: Some("human-1".to_string()),
            humans: vec![
                RenderTranscriptHuman {
                    human_id: "human-1".to_string(),
                    name: "Alice".to_string(),
                },
                RenderTranscriptHuman {
                    human_id: "human-2".to_string(),
                    name: "Bob".to_string(),
                },
            ],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].speaker_label, "Alice");
        assert_eq!(segments[0].text, "hello");
        assert_eq!(segments[1].speaker_label, "Bob");
        assert_eq!(segments[1].text, "world");
    }

    #[test]
    fn grouped_channel_inputs_keep_words_in_sentence_segments() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![
                RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![
                        word("mic-1", " Hello", 0, 400, 0),
                        word("mic-2", " world.", 400, 800, 0),
                    ],
                    assignments: vec![],
                },
                RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![
                        word("remote-1", " Remote", 0, 400, 1),
                        word("remote-2", " reply.", 400, 800, 1),
                    ],
                    assignments: vec![],
                },
            ],
            participant_human_ids: vec![],
            self_human_id: None,
            humans: vec![],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "Hello world.");
        assert_eq!(segments[1].text, "Remote reply.");
        assert_eq!(
            segments[0]
                .words
                .iter()
                .map(|word| word.id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("mic-1"), Some("mic-2")]
        );
        assert_eq!(
            segments[1]
                .words
                .iter()
                .map(|word| word.id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("remote-1"), Some("remote-2")]
        );
    }

    #[test]
    fn does_not_cap_unknown_voices_to_the_invited_participant_count() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word_si("w1", " one", 0, 100, 2, 0),
                    word_si("w2", " two", 200, 300, 2, 1),
                    word_si("w3", " three", 400, 500, 2, 2),
                ],
                assignments: vec![],
            }],
            participant_human_ids: vec!["self".to_string(), "remote".to_string()],
            self_human_id: Some("self".to_string()),
            humans: vec![],
        });

        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].speaker_label, "Speaker 1");
        assert_eq!(segments[1].speaker_label, "Speaker 2");
        assert_eq!(segments[2].speaker_label, "Speaker 3");
    }

    #[test]
    fn preserves_shared_microphone_turns_without_capture_context() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word_si("w1", " hello", 0, 100, 0, 0),
                    word_si("w2", " hi", 100, 200, 0, 1),
                    word_si("w3", " again", 200, 300, 0, 0),
                ],
                assignments: vec![],
            }],
            participant_human_ids: vec![],
            self_human_id: Some("self".to_string()),
            humans: vec![RenderTranscriptHuman {
                human_id: "self".to_string(),
                name: "Me".to_string(),
            }],
        });

        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments
                .iter()
                .map(|s| s.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Speaker 1", "Speaker 2", "Speaker 1"]
        );
        assert_eq!(segments[0].key.speaker_index, Some(0));
        assert!(segments.iter().all(|s| s.key.speaker_human_id.is_none()));
    }

    #[test]
    fn explicit_channel_assignment_wins_over_participant_default() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word("w1", " hello", 0, 100, 0),
                    word("w2", " world", 120, 240, 1),
                ],
                assignments: vec![channel_assignment(
                    "human-pinned",
                    ChannelProfile::RemoteParty,
                )],
            }],
            participant_human_ids: vec!["self".to_string(), "remote".to_string()],
            self_human_id: Some("self".to_string()),
            humans: vec![
                RenderTranscriptHuman {
                    human_id: "self".to_string(),
                    name: "Me".to_string(),
                },
                RenderTranscriptHuman {
                    human_id: "human-pinned".to_string(),
                    name: "Pinned".to_string(),
                },
                RenderTranscriptHuman {
                    human_id: "remote".to_string(),
                    name: "Remote".to_string(),
                },
            ],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].speaker_label, "Me");
        assert_eq!(segments[1].speaker_label, "Pinned");
    }

    #[test]
    fn normalizes_word_spacing_for_rendered_segments() {
        let words = normalize_rendered_segment_words(vec![
            SegmentWord {
                text: "What".to_string(),
                start_ms: 0,
                end_ms: 100,
                channel: crate::ChannelProfile::DirectMic,
                is_final: true,
                id: Some("w1".to_string()),
            },
            SegmentWord {
                text: "do".to_string(),
                start_ms: 100,
                end_ms: 200,
                channel: crate::ChannelProfile::DirectMic,
                is_final: true,
                id: Some("w2".to_string()),
            },
            SegmentWord {
                text: "'s".to_string(),
                start_ms: 200,
                end_ms: 250,
                channel: crate::ChannelProfile::DirectMic,
                is_final: true,
                id: Some("w3".to_string()),
            },
        ]);

        assert_eq!(words[0].text, "What");
        assert_eq!(words[1].text, " do");
        assert_eq!(words[2].text, "'s");
    }

    #[test]
    fn propagates_remote_labels_when_complete_channel_is_requested() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word("w1", " remote", 0, 100, 1),
                    word("w2", " reply", 120, 220, 1),
                ],
                assignments: vec![channel_assignment("remote", ChannelProfile::RemoteParty)],
            }],
            participant_human_ids: vec!["self".to_string(), "remote".to_string()],
            self_human_id: None,
            humans: vec![RenderTranscriptHuman {
                human_id: "remote".to_string(),
                name: "Remote".to_string(),
            }],
        });

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].speaker_label, "Remote");
        assert_eq!(segments[0].text, "remote reply");
    }

    #[test]
    fn keeps_same_provider_speaker_index_isolated_per_channel() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word_si("w1", " john", 0, 100, 0, 0),
                    word_si("w1b", " says", 120, 220, 0, 0),
                    word_si("w1c", " hi", 240, 340, 0, 0),
                    word_si("w2", " janet", 500, 600, 1, 0),
                    word_si("w2b", " replies", 620, 720, 1, 0),
                    word_si("w2c", " back", 740, 840, 1, 0),
                    word_si("w3", " again", 1_000, 1_100, 0, 0),
                ],
                assignments: vec![
                    speaker_assignment("john", ChannelProfile::DirectMic, 0),
                    speaker_assignment("janet", ChannelProfile::RemoteParty, 0),
                ],
            }],
            participant_human_ids: vec![],
            self_human_id: None,
            humans: vec![
                RenderTranscriptHuman {
                    human_id: "john".to_string(),
                    name: "John".to_string(),
                },
                RenderTranscriptHuman {
                    human_id: "janet".to_string(),
                    name: "Janet".to_string(),
                },
            ],
        });

        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].speaker_label, "John");
        assert_eq!(segments[1].speaker_label, "Janet");
        assert_eq!(segments[2].speaker_label, "John");
    }

    #[test]
    fn normalizes_multi_row_offsets_from_earliest_transcript() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![
                RenderTranscriptInput {
                    started_at: Some(5_000),
                    words: vec![word("late", " later", 100, 200, 1)],
                    assignments: vec![],
                },
                RenderTranscriptInput {
                    started_at: Some(1_000),
                    words: vec![word("early", " hello", 0, 100, 0)],
                    assignments: vec![],
                },
            ],
            participant_human_ids: vec!["self".to_string(), "remote".to_string()],
            self_human_id: Some("self".to_string()),
            humans: vec![RenderTranscriptHuman {
                human_id: "self".to_string(),
                name: "Me".to_string(),
            }],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "hello");
        assert_eq!(segments[0].start_ms, 0);
        assert_eq!(segments[1].text, "later");
        assert_eq!(segments[1].start_ms, 4_100);
    }

    #[test]
    fn propagates_remote_labels_when_self_not_in_participant_list() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words: vec![
                    word("w1", " hello", 0, 100, 0),
                    word("w2", " remote", 120, 220, 1),
                    word("w3", " more", 240, 340, 1),
                ],
                assignments: vec![channel_assignment("remote", ChannelProfile::RemoteParty)],
            }],
            participant_human_ids: vec!["remote".to_string()],
            self_human_id: Some("self".to_string()),
            humans: vec![
                RenderTranscriptHuman {
                    human_id: "self".to_string(),
                    name: "Me".to_string(),
                },
                RenderTranscriptHuman {
                    human_id: "remote".to_string(),
                    name: "Remote".to_string(),
                },
            ],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].speaker_label, "Me");
        assert_eq!(segments[1].speaker_label, "Remote");
        assert_eq!(segments[1].text, "remote more");
    }

    #[test]
    fn keeps_missing_started_at_rows_anchored_at_zero() {
        let segments = render_transcript_segments(RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![
                RenderTranscriptInput {
                    started_at: None,
                    words: vec![word("missing-start", " hello", 0, 100, 0)],
                    assignments: vec![],
                },
                RenderTranscriptInput {
                    started_at: Some(1_000),
                    words: vec![word("known-start", " later", 100, 200, 1)],
                    assignments: vec![],
                },
            ],
            participant_human_ids: vec!["self".to_string(), "remote".to_string()],
            self_human_id: Some("self".to_string()),
            humans: vec![RenderTranscriptHuman {
                human_id: "self".to_string(),
                name: "Me".to_string(),
            }],
        });

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "hello");
        assert_eq!(segments[0].start_ms, 0);
        assert_eq!(segments[1].text, "later");
        assert_eq!(segments[1].start_ms, 100);
    }

    fn call_request(
        assignments: Vec<IdentityAssignment>,
        humans: &[(&str, &str)],
        mic_only: bool,
    ) -> RenderTranscriptRequest {
        let mut words = vec![
            word_si("r1", " Remote", 0, 400, 1, 0),
            word_si("r2", " first.", 400, 800, 1, 0),
            word_si("m1", " Mic", 2_000, 2_400, 0, 0),
            word_si("m2", " reply.", 2_400, 2_800, 0, 0),
            word_si("r3", " Other", 4_000, 4_400, 1, 1),
            word_si("r4", " guest.", 4_400, 4_800, 1, 1),
            word_si("m3", " Second", 6_000, 6_400, 0, 1),
            word_si("m4", " voice.", 6_400, 6_800, 0, 1),
        ];
        if mic_only {
            words.retain(|word| word.channel == 0);
        }
        RenderTranscriptRequest {
            speaker_context: None,
            preview: None,
            transcripts: vec![RenderTranscriptInput {
                started_at: Some(0),
                words,
                assignments,
            }],
            participant_human_ids: vec![],
            self_human_id: Some("self".to_string()),
            humans: humans
                .iter()
                .map(|(human_id, name)| RenderTranscriptHuman {
                    human_id: human_id.to_string(),
                    name: name.to_string(),
                })
                .collect(),
        }
    }

    fn labels(segments: &[RenderedTranscriptSegment]) -> Vec<&str> {
        segments
            .iter()
            .map(|segment| segment.speaker_label.as_str())
            .collect()
    }

    #[test]
    fn call_microphone_speech_is_labeled_with_the_users_name() {
        let segments =
            render_transcript_segments(call_request(vec![], &[("self", "Alex Rivera")], false));
        assert_eq!(
            labels(&segments),
            ["Speaker 1", "Alex Rivera", "Speaker 2", "Alex Rivera"]
        );

        let unnamed = render_transcript_segments(call_request(vec![], &[], false));
        assert_eq!(labels(&unnamed), ["Speaker 1", "You", "Speaker 2", "You"]);

        // One microphone in a room can hear several people, so it keeps diarized labels.
        let in_person =
            render_transcript_segments(call_request(vec![], &[("self", "Alex Rivera")], true));
        assert_eq!(labels(&in_person), ["Speaker 1", "Speaker 2"]);

        let assigned = render_transcript_segments(call_request(
            vec![speaker_assignment("guest", ChannelProfile::DirectMic, 1)],
            &[("self", "Alex Rivera"), ("guest", "Jordan Lee")],
            false,
        ));
        assert_eq!(
            labels(&assigned),
            ["Speaker 1", "Alex Rivera", "Speaker 2", "Jordan Lee"]
        );
    }
}
