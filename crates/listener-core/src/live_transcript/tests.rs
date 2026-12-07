use owhisper_interface::stream::{Alternatives, Channel, Metadata, ModelInfo, Word};

use super::*;

fn transcript_response_at(
    transcript: &str,
    words: Vec<Word>,
    is_final: bool,
    channel_idx: i32,
    start: f64,
    duration: f64,
) -> StreamResponse {
    StreamResponse::TranscriptResponse {
        start,
        duration,
        is_final,
        speech_final: is_final,
        from_finalize: false,
        channel: Channel {
            alternatives: vec![Alternatives {
                transcript: transcript.to_string(),
                words,
                confidence: 1.0,
                languages: vec![],
            }],
        },
        metadata: Metadata {
            request_id: "request".to_string(),
            model_info: ModelInfo {
                name: "model".to_string(),
                version: "1".to_string(),
                arch: "test".to_string(),
            },
            model_uuid: "uuid".to_string(),
            extra: None,
        },
        channel_index: vec![channel_idx, 2],
    }
}

fn word(text: &str, start: f64, end: f64) -> Word {
    Word {
        word: text.to_string(),
        start,
        end,
        confidence: 1.0,
        speaker: None,
        punctuated_word: Some(text.to_string()),
        language: None,
    }
}

fn words_from_text(text: &str, start: f64, duration: f64) -> Vec<Word> {
    let parts = text.split_whitespace().collect::<Vec<_>>();
    let count = parts.len();

    parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            let word_start = start + (index as f64 / count as f64) * duration;
            let word_end = start + ((index + 1) as f64 / count as f64) * duration;
            word(part, word_start, word_end)
        })
        .collect()
}

#[test]
fn soniqo_normalizer_retimes_cumulative_partials() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();

    let mut first =
        transcript_response_at("see", vec![word("see", 0.0, 0.25)], false, 0, 0.0, 0.25);
    normalizer.normalize(&mut first);

    let mut second = transcript_response_at(
        "see the need",
        vec![
            word("see", 0.25, 0.33),
            word("the", 0.33, 0.41),
            word("need", 0.41, 0.50),
        ],
        false,
        0,
        0.25,
        0.25,
    );
    normalizer.normalize(&mut second);

    let StreamResponse::TranscriptResponse {
        start,
        duration,
        channel,
        ..
    } = second
    else {
        panic!("expected transcript response");
    };
    let words = &channel.alternatives[0].words;

    assert_eq!(start, 0.0);
    assert_eq!(duration, 0.5);
    assert_eq!(words.len(), 3);
    assert_eq!(words[0].word, "see");
    assert_eq!(words[0].start, 0.0);
    assert_eq!(words[2].end, 0.45);
}

#[test]
fn soniqo_normalizer_trims_sliding_overlap() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();

    let mut first = transcript_response_at(
        "see the need",
        vec![
            word("see", 0.0, 0.20),
            word("the", 0.20, 0.40),
            word("need", 0.40, 0.60),
        ],
        false,
        0,
        0.0,
        0.60,
    );
    normalizer.normalize(&mut first);

    let mut second = transcript_response_at(
        "the need now",
        vec![
            word("the", 0.60, 0.70),
            word("need", 0.70, 0.80),
            word("now", 0.80, 0.90),
        ],
        false,
        0,
        0.60,
        0.30,
    );
    normalizer.normalize(&mut second);

    let StreamResponse::TranscriptResponse { channel, .. } = second else {
        panic!("expected transcript response");
    };
    let alternative = &channel.alternatives[0];

    assert_eq!(alternative.transcript, "now");
    assert_eq!(
        alternative
            .words
            .iter()
            .map(|word| word.word.as_str())
            .collect::<Vec<_>>(),
        vec!["now"],
    );
}

#[test]
fn soniqo_normalizer_updates_active_tokens_when_overlap_drains_partial() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();

    let mut first = transcript_response_at(
        "see the need",
        vec![
            word("see", 0.0, 0.20),
            word("the", 0.20, 0.40),
            word("need", 0.40, 0.60),
        ],
        false,
        0,
        0.0,
        0.60,
    );
    normalizer.normalize(&mut first);

    let mut second = transcript_response_at(
        "the need",
        vec![word("the", 0.60, 0.70), word("need", 0.70, 0.80)],
        false,
        0,
        0.60,
        0.20,
    );
    normalizer.normalize(&mut second);

    let StreamResponse::TranscriptResponse { channel, .. } = second else {
        panic!("expected transcript response");
    };
    assert!(channel.alternatives[0].words.is_empty());

    let state = normalizer.channels.get(&0).expect("channel state");
    assert_eq!(state.active_tokens, vec!["the", "need"]);
    assert_eq!(state.active_start_ms, Some(600));
}

#[test]
fn soniqo_prefix_drain_counts_normalized_tokens_not_words() {
    let mut alternative = Alternatives {
        transcript: ", the need now".to_string(),
        words: vec![
            word(",", 0.60, 0.62),
            word("the", 0.62, 0.70),
            word("need", 0.70, 0.80),
            word("now", 0.80, 0.90),
        ],
        confidence: 1.0,
        languages: vec![],
    };
    let mut current_tokens = normalize_tokens_for_overlap(&alternative.words);

    drain_soniqo_prefix(&mut alternative, &mut current_tokens, 2);

    assert_eq!(alternative.transcript, "now");
    assert_eq!(
        alternative
            .words
            .iter()
            .map(|word| word.word.as_str())
            .collect::<Vec<_>>(),
        vec!["now"],
    );
    assert_eq!(current_tokens, vec!["now"]);
}

#[test]
fn soniqo_normalizer_drops_repeated_committed_history() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();
    let repeated = "and it tested if you feel";

    let mut first = transcript_response_at(
        repeated,
        words_from_text(repeated, 0.0, 1.0),
        true,
        0,
        0.0,
        1.0,
    );
    normalizer.normalize(&mut first);

    let mut second = transcript_response_at(
        repeated,
        words_from_text(repeated, 10.0, 1.0),
        true,
        0,
        10.0,
        1.0,
    );
    normalizer.normalize(&mut second);

    let StreamResponse::TranscriptResponse { channel, .. } = second else {
        panic!("expected transcript response");
    };
    let alternative = &channel.alternatives[0];

    assert!(alternative.words.is_empty());
    assert_eq!(alternative.transcript, "");
}

#[test]
fn soniqo_normalizer_trims_repeated_committed_prefix_from_later_update() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();
    let repeated = "and it tested if you feel";
    let filler = "centralized online url for";
    let repeated_with_tail = "and it tested if you feel like new material";

    let mut first = transcript_response_at(
        repeated,
        words_from_text(repeated, 0.0, 1.0),
        true,
        0,
        0.0,
        1.0,
    );
    normalizer.normalize(&mut first);

    let mut second =
        transcript_response_at(filler, words_from_text(filler, 2.0, 1.0), true, 0, 2.0, 1.0);
    normalizer.normalize(&mut second);

    let mut third = transcript_response_at(
        repeated_with_tail,
        words_from_text(repeated_with_tail, 10.0, 1.0),
        false,
        0,
        10.0,
        1.0,
    );
    normalizer.normalize(&mut third);

    let StreamResponse::TranscriptResponse { channel, .. } = third else {
        panic!("expected transcript response");
    };
    let alternative = &channel.alternatives[0];

    assert_eq!(alternative.transcript, "like new material");
    assert_eq!(
        alternative
            .words
            .iter()
            .map(|word| word.word.as_str())
            .collect::<Vec<_>>(),
        vec!["like", "new", "material"],
    );
}

#[test]
fn soniqo_normalizer_collapses_internal_partial_loop() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();
    let looped = concat!(
        "yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior develop ",
        "yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior developer's ",
        "kind of like private freak out it's it's a very difficult problem set because ",
        "it's so you know yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior developer's ",
        "kind of like private freak out it's it's a very"
    );

    let mut response = transcript_response_at(
        looped,
        words_from_text(looped, 0.0, 10.0),
        false,
        0,
        0.0,
        10.0,
    );
    normalizer.normalize(&mut response);

    let StreamResponse::TranscriptResponse { channel, .. } = response else {
        panic!("expected transcript response");
    };
    let transcript = &channel.alternatives[0].transcript;

    assert_eq!(transcript.matches("yeah but but").count(), 1);
    assert!(transcript.contains("private freak out"));
}

#[test]
fn soniqo_normalizer_keeps_newer_near_adjacent_internal_rewrite() {
    let mut normalizer = SoniqoTranscriptNormalizer::default();
    let looped = concat!(
        "and something an example i think that should give you pause the big signat ",
        "and something an example i think that should give you pause the big signature ",
        "success so far is certainly alpha fold and of course alph ",
        "and something an example i think that should give you pause the big signature ",
        "success so far is certainly alpha fold and of course alph actually isn't about ai",
    );

    let mut response = transcript_response_at(
        looped,
        words_from_text(looped, 11.0, 13.0),
        false,
        0,
        11.0,
        13.0,
    );
    normalizer.normalize(&mut response);

    let StreamResponse::TranscriptResponse {
        start,
        duration,
        channel,
        ..
    } = response
    else {
        panic!("expected transcript response");
    };
    let transcript = &channel.alternatives[0].transcript;

    assert!(start > 11.0);
    assert!(duration < 13.0);
    assert_eq!(transcript.matches("and something an example").count(), 1);
    assert!(!transcript.contains("big signat and something"));
    assert!(transcript.contains("big signature success so far is certainly alpha fold"));
    assert!(transcript.contains("actually isn't about ai"));
}

#[test]
fn soniqo_engine_replaces_cumulative_live_partials() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);

    let first = transcript_response_at("see", vec![word("see", 0.0, 0.25)], false, 0, 0.0, 0.25);
    engine.process(&first).expect("first update");

    let second = transcript_response_at(
        "see the need",
        vec![
            word("see", 0.25, 0.33),
            word("the", 0.33, 0.41),
            word("need", 0.41, 0.50),
        ],
        false,
        0,
        0.25,
        0.25,
    );
    let update = engine.process(&second).expect("second update");
    let segment_delta = update.segment_delta.expect("segment delta");

    assert_eq!(segment_delta.upserts.len(), 1);
    assert_eq!(segment_delta.upserts[0].text, "see the need");
}

#[test]
fn soniqo_engine_replaces_rewritten_live_partial_snapshots() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);

    let first_text = "i've come up with that if you";
    let first = transcript_response_at(
        first_text,
        words_from_text(first_text, 0.0, 0.25),
        false,
        0,
        0.0,
        0.25,
    );
    engine.process(&first).expect("first update");

    let second_text = "i come up with that if you're much smarter actually";
    let second = transcript_response_at(
        second_text,
        words_from_text(second_text, 0.25, 0.25),
        false,
        0,
        0.25,
        0.25,
    );
    let update = engine.process(&second).expect("second update");
    let segment_delta = update.segment_delta.expect("segment delta");

    assert_eq!(segment_delta.upserts.len(), 1);
    assert_eq!(segment_delta.upserts[0].text, second_text);
}

#[test]
fn soniqo_engine_does_not_persist_repeated_final_history() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);
    let repeated = "and it tested if you feel";

    let first = transcript_response_at(
        repeated,
        words_from_text(repeated, 0.0, 1.0),
        true,
        0,
        0.0,
        1.0,
    );
    let first_update = engine.process(&first).expect("first update");

    let second = transcript_response_at(
        repeated,
        words_from_text(repeated, 10.0, 1.0),
        true,
        0,
        10.0,
        1.0,
    );
    assert!(engine.process(&second).is_none());

    let flush_update = engine.flush().expect("flush update");
    let final_text = first_update
        .transcript_delta
        .new_words
        .iter()
        .chain(flush_update.transcript_delta.new_words.iter())
        .map(|word| word.text.as_str())
        .collect::<String>();

    assert_eq!(final_text.trim(), repeated);
}

#[test]
fn soniqo_engine_persists_remaining_partial_without_internal_loop() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);
    let looped = concat!(
        "yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior develop ",
        "yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior developer's ",
        "kind of like private freak out it's it's a very difficult problem set because ",
        "it's so you know yeah but but there's super valuable information in there right ",
        "it's just like it's a little bit like extracting it out of this like junior developer's ",
        "kind of like private freak out it's it's a very"
    );
    let response = transcript_response_at(
        looped,
        words_from_text(looped, 0.0, 10.0),
        false,
        0,
        0.0,
        10.0,
    );

    engine.process(&response).expect("partial update");
    let flush_update = engine.flush().expect("flush update");
    let segment_delta = flush_update.segment_delta.expect("segment delta");
    let final_text = flush_update
        .transcript_delta
        .new_words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<String>();

    assert!(!flush_update.transcript_delta.new_words.is_empty());
    assert!(flush_update.transcript_delta.partials.is_empty());
    assert_eq!(final_text.matches("yeah but but").count(), 1);
    assert!(final_text.contains("private freak out"));
    assert!(!segment_delta.upserts.is_empty());
}

#[test]
fn soniqo_engine_persists_unfinalized_live_tail_on_flush() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);
    let response = transcript_response_at(
        "visible final tail",
        words_from_text("visible final tail", 10.0, 1.0),
        false,
        0,
        10.0,
        1.0,
    );

    engine.process(&response).expect("partial update");
    let flush_update = engine.flush().expect("flush update");
    let final_text = flush_update
        .transcript_delta
        .new_words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<String>();

    assert_eq!(final_text.trim(), "visible final tail");
    assert!(flush_update.transcript_delta.partials.is_empty());
}

#[test]
fn soniqo_engine_persists_model_final_words_on_flush() {
    let mut engine = LiveTranscriptEngine::new("soniqo", &[], None);
    let response = transcript_response_at(
        "hello world",
        words_from_text("hello world", 0.0, 1.0),
        true,
        0,
        0.0,
        1.0,
    );

    let first_update = engine.process(&response).expect("first update");
    let flush_update = engine.flush().expect("flush update");
    let final_text = first_update
        .transcript_delta
        .new_words
        .iter()
        .chain(flush_update.transcript_delta.new_words.iter())
        .map(|word| word.text.as_str())
        .collect::<String>();

    assert_eq!(final_text.trim(), "hello world");
    assert!(flush_update.transcript_delta.partials.is_empty());
}

#[test]
fn apple_speech_engine_does_not_commit_volatile_hypotheses() {
    let mut engine = LiveTranscriptEngine::new("apple-speech", &[], None);
    let partial = transcript_response_at(
        "what do you think",
        words_from_text("what do you think", 0.0, 4.0),
        false,
        1,
        0.0,
        4.0,
    );
    engine.process(&partial).expect("partial update");

    let final_response = transcript_response_at(
        "what do you think about open source",
        words_from_text("what do you think about open source", 4.0, 4.0),
        true,
        1,
        4.0,
        4.0,
    );
    let final_update = engine.process(&final_response).expect("final update");
    let flush_update = engine.flush().expect("flush update");
    let final_text = final_update
        .transcript_delta
        .new_words
        .iter()
        .chain(flush_update.transcript_delta.new_words.iter())
        .map(|word| word.text.as_str())
        .collect::<String>();

    assert_eq!(final_text.trim(), "what do you think about open source");
    assert!(flush_update.transcript_delta.partials.is_empty());
}

#[test]
fn apple_speech_engine_drops_unfinalized_hypothesis_on_flush() {
    let mut engine = LiveTranscriptEngine::new("apple-speech", &[], None);
    let response = transcript_response_at(
        "volatile tail",
        words_from_text("volatile tail", 10.0, 1.0),
        false,
        1,
        10.0,
        1.0,
    );

    engine.process(&response).expect("partial update");
    let flush_update = engine.flush().expect("flush update");

    assert!(flush_update.transcript_delta.new_words.is_empty());
    assert!(flush_update.transcript_delta.partials.is_empty());
}

#[test]
fn preserves_provider_speakers_beyond_calendar_attendance() {
    let mut engine = LiveTranscriptEngine::new("deepgram", &["remote".into()], Some("self"));
    let mut first = word("first", 0.0, 0.5);
    first.speaker = Some(0);
    let mut second = word("second", 0.5, 1.0);
    second.speaker = Some(7);
    let response = transcript_response_at("first second", vec![first, second], true, 1, 0.0, 1.0);
    let update = engine.process(&response).unwrap();
    let flushed = engine.flush().unwrap();
    assert_eq!(
        update
            .transcript_delta
            .new_words
            .iter()
            .chain(&flushed.transcript_delta.new_words)
            .map(|word| word.speaker_index)
            .collect::<Vec<_>>(),
        [Some(0), Some(7)]
    );
    let mut segments = update.segment_delta.unwrap().upserts;
    segments.extend(flushed.segment_delta.unwrap().upserts);
    assert!(
        segments
            .iter()
            .any(|segment| segment.key.speaker_index == Some(0))
    );
    assert!(
        segments
            .iter()
            .any(|segment| segment.key.speaker_index == Some(7))
    );
    assert!(
        segments
            .iter()
            .all(|segment| segment.key.speaker_human_id.is_none())
    );
}

// A listener reconnect keeps the session's engine and replays the last few seconds of audio into
// the new stream, where the provider re-transcribes them with slightly different timing.
#[test]
fn checkpointed_engine_ignores_replayed_words_and_keeps_segments_continuous() {
    let mut engine = LiveTranscriptEngine::new("deepgram", &[], Some("self"));
    let final_at = |text: &str, start: f64, end: f64| {
        transcript_response_at(
            &format!(" {text}"),
            vec![word(text, start, end)],
            true,
            0,
            start,
            end - start,
        )
    };
    let emitted = |update: Option<LiveTranscriptUpdate>| {
        update
            .map(|update| {
                update
                    .transcript_delta
                    .new_words
                    .iter()
                    .map(|word| word.text.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    let mut words = emitted(engine.process(&final_at("hello", 0.0, 0.4)));
    words.extend(emitted(engine.process(&final_at("there", 0.4, 0.9))));
    let checkpoint = engine.checkpoint().expect("held word is delivered");
    words.extend(emitted(Some(checkpoint.clone())));
    assert_eq!(words, ["hello", "there"]);
    let segment_id = checkpoint.segment_delta.unwrap().upserts[0].id.clone();

    // Replay: "there" again with 30 ms of jitter, then new speech.
    assert!(emitted(engine.process(&final_at("there", 0.43, 0.92))).is_empty());
    words.extend(emitted(engine.process(&final_at("friend", 0.92, 1.3))));
    let flushed = engine.flush().expect("flush delivers the held word");
    words.extend(emitted(Some(flushed.clone())));
    assert_eq!(words, ["hello", "there", "friend"]);

    let segment_delta = flushed.segment_delta.unwrap();
    assert_eq!(
        segment_delta.upserts.len(),
        1,
        "the speaker's turn stays one segment"
    );
    assert_eq!(segment_delta.upserts[0].text, "hello there friend");
    assert_eq!(
        segment_delta.removed_ids,
        [segment_id],
        "the segment grows instead of a second one starting at the reconnect"
    );
}

// A reconnect opens a new provider session, which numbers its voices from zero again whoever is
// speaking, so its speaker 0 is not the voice the user named before the drop.
#[test]
fn reconnected_stream_keeps_its_voices_apart_from_the_dropped_streams() {
    let artem = IdentityAssignment {
        human_id: "artem".to_string(),
        scope: anlg_transcript::IdentityScope::ChannelSpeaker {
            channel: anlg_transcript::ChannelProfile::RemoteParty,
            speaker_index: 0,
        },
    };
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &[],
        Some("self"),
        vec![artem.clone()],
        false,
        0,
    );
    let spoken = |text: &str, start: f64, speaker: i32| {
        let mut words = words_from_text(text, start, 1.0);
        for word in &mut words {
            word.speaker = Some(speaker);
        }
        transcript_response_at(text, words, true, 1, start, 1.0)
    };
    let mut segments = std::collections::HashMap::new();
    let mut apply = |delta: Option<LiveTranscriptSegmentDelta>| {
        for id in delta.iter().flat_map(|delta| &delta.removed_ids) {
            segments.remove(id);
        }
        for segment in delta.into_iter().flat_map(|delta| delta.upserts) {
            segments.insert(segment.id.clone(), segment);
        }
    };
    let segment_delta = |update: Option<LiveTranscriptUpdate>| update?.segment_delta;

    apply(segment_delta(engine.process(&spoken(
        "thanks for joining everyone",
        0.0,
        0,
    ))));
    // The dropped listener checkpoints the engine and its replacement re-applies identities.
    apply(segment_delta(engine.checkpoint()));
    apply(engine.update_identities(&[], Some("self"), vec![artem], false, 10_000));
    apply(segment_delta(engine.process(&spoken(
        "hi I am the new guest",
        10.0,
        0,
    ))));
    apply(segment_delta(engine.flush()));

    let by_text = |needle: &str| {
        segments
            .values()
            .find(|segment| segment.text.contains(needle))
            .unwrap_or_else(|| panic!("no segment holds {needle:?}"))
            .key
            .clone()
    };
    let before = by_text("thanks for joining");
    let after = by_text("new guest");
    assert_eq!(
        before.speaker_index,
        Some(0),
        "the first stream keeps its keys"
    );
    assert_eq!(before.speaker_human_id.as_deref(), Some("artem"));
    assert_ne!(after, before, "a new session's speaker 0 is another voice");
    assert_eq!(after.speaker_human_id, None, "it does not inherit the name");
    assert_eq!(
        after.speaker_index,
        Some(1),
        "it takes the next index after the dropped stream's voices"
    );
}

#[test]
fn updating_attendance_does_not_merge_remote_voices() {
    let mut engine = LiveTranscriptEngine::new("deepgram", &[], Some("self"));
    engine.update_identities(&["remote".into()], Some("self"), vec![], false, 0);
    let mut spoken = word("hello", 0.0, 0.5);
    spoken.speaker = Some(7);
    let response = transcript_response_at("hello", vec![spoken], true, 1, 0.0, 0.5);
    engine.process(&response);
    let update = engine.flush().unwrap();
    assert_eq!(update.transcript_delta.new_words[0].speaker_index, Some(7));
    assert_eq!(
        update.segment_delta.unwrap().upserts[0].key.speaker_index,
        Some(7)
    );
}

#[test]
fn speaker_assignment_names_later_segments_from_the_same_speaker() {
    let participants = ["self".to_string(), "artem".to_string(), "guest".to_string()];
    let mut engine = LiveTranscriptEngine::new("deepgram", &participants, Some("self"));
    let spoken = |text: &str, start: f64, speaker: i32| {
        let mut words = words_from_text(text, start, 1.0);
        for word in &mut words {
            word.speaker = Some(speaker);
        }
        transcript_response_at(text, words, true, 1, start, 1.0)
    };

    let first = engine
        .process(&spoken("ah okay it is this week", 0.0, 0))
        .expect("first update");
    let first_segments = first.segment_delta.expect("first segments").upserts;
    assert_eq!(first_segments.len(), 1);
    assert_eq!(first_segments[0].key.speaker_index, Some(0));
    assert_eq!(first_segments[0].key.speaker_human_id, None);

    let relabeled = engine
        .update_identities(
            &participants,
            Some("self"),
            vec![IdentityAssignment {
                human_id: "artem".to_string(),
                scope: anlg_transcript::IdentityScope::ChannelSpeaker {
                    channel: anlg_transcript::ChannelProfile::RemoteParty,
                    speaker_index: 0,
                },
            }],
            false,
            0,
        )
        .expect("assignment relabels the segment already on screen");
    assert_eq!(relabeled.upserts.len(), 1);
    assert_eq!(
        relabeled.upserts[0].key.speaker_human_id.as_deref(),
        Some("artem")
    );
    assert_eq!(relabeled.removed_ids, vec![first_segments[0].id.clone()]);

    let later = engine
        .process(&spoken("yeah let us discuss it", 10.0, 0))
        .expect("later update");
    let later_segments = later.segment_delta.expect("later segments").upserts;
    assert_eq!(later_segments.len(), 1);
    assert_eq!(
        later_segments[0].key.speaker_human_id.as_deref(),
        Some("artem")
    );
    assert!(later_segments[0].text.ends_with("yeah let us discuss it"));

    // The processor holds the newest words as partials until the stream moves
    // on, so flush to settle the other speaker's turn.
    engine
        .process(&spoken("nice", 20.0, 1))
        .expect("other speaker update");
    let settled = engine.flush().expect("flush update");
    let settled_segments = settled.segment_delta.expect("settled segments").upserts;
    let other = settled_segments
        .iter()
        .find(|segment| segment.text == "nice")
        .expect("the other speaker gets a segment of their own");
    assert_eq!(other.key.speaker_index, Some(1));
    assert_eq!(other.key.speaker_human_id, None);
    assert!(
        settled_segments
            .iter()
            .filter(|segment| segment.key.speaker_human_id.as_deref() == Some("artem"))
            .all(|segment| !segment.text.contains("nice"))
    );
}

#[test]
fn isolated_mic_names_indexless_words_as_self() {
    let participants = ["self".to_string()];
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &participants,
        Some("self"),
        vec![],
        true,
        0,
    );

    let update = engine
        .process(&transcript_response_at(
            "hello there",
            words_from_text("hello there", 0.0, 1.0),
            true,
            0,
            0.0,
            1.0,
        ))
        .expect("update");
    let segments = update.segment_delta.expect("segments").upserts;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].key.speaker_human_id.as_deref(), Some("self"));
}

#[test]
fn shared_mic_keeps_indexless_words_anonymous() {
    let participants = ["self".to_string()];
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &participants,
        Some("self"),
        vec![],
        false,
        0,
    );

    let update = engine
        .process(&transcript_response_at(
            "hello there",
            words_from_text("hello there", 0.0, 1.0),
            true,
            0,
            0.0,
            1.0,
        ))
        .expect("update");
    let segments = update.segment_delta.expect("segments").upserts;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].key.speaker_human_id, None);
}

#[test]
fn isolation_start_keeps_earlier_words_anonymous() {
    let participants = ["self".to_string()];
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &participants,
        Some("self"),
        vec![],
        false,
        0,
    );

    engine
        .process(&transcript_response_at(
            "guest speaks",
            words_from_text("guest speaks", 0.0, 1.0),
            true,
            0,
            0.0,
            1.0,
        ))
        .expect("shared-era update");

    if let Some(delta) = engine.update_identities(&participants, Some("self"), vec![], true, 2000) {
        assert!(
            delta
                .upserts
                .iter()
                .filter(|segment| segment.text.contains("guest speaks"))
                .all(|segment| segment.key.speaker_human_id.is_none()),
            "shared-era words must not inherit the owner when isolation starts"
        );
    }

    let update = engine
        .process(&transcript_response_at(
            "owner speaks",
            words_from_text("owner speaks", 3.0, 1.0),
            true,
            0,
            3.0,
            1.0,
        ))
        .expect("isolated-era update");
    let segments = update.segment_delta.expect("segments").upserts;
    let owner = segments
        .iter()
        .find(|segment| segment.text.contains("owner speaks"))
        .expect("isolated-era segment");
    assert_eq!(owner.key.speaker_human_id.as_deref(), Some("self"));
}

#[test]
fn isolation_end_keeps_earlier_isolated_words_named() {
    let participants = ["self".to_string()];
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &participants,
        Some("self"),
        vec![],
        true,
        0,
    );

    engine
        .process(&transcript_response_at(
            "owner speaks",
            words_from_text("owner speaks", 0.0, 1.0),
            true,
            0,
            0.0,
            1.0,
        ))
        .expect("isolated-era update");

    if let Some(delta) = engine.update_identities(&participants, Some("self"), vec![], false, 2000)
    {
        assert!(
            delta
                .upserts
                .iter()
                .filter(|segment| segment.text.contains("owner speaks"))
                .all(|segment| segment.key.speaker_human_id.as_deref() == Some("self")),
            "isolated-era words keep the owner after isolation ends"
        );
    }

    let update = engine
        .process(&transcript_response_at(
            "guest speaks",
            words_from_text("guest speaks", 3.0, 1.0),
            true,
            0,
            3.0,
            1.0,
        ))
        .expect("shared-era update");
    let segments = update.segment_delta.expect("segments").upserts;
    let guest = segments
        .iter()
        .find(|segment| segment.text.contains("guest speaks"))
        .expect("shared-era segment");
    assert_eq!(guest.key.speaker_human_id, None);
}

#[test]
fn isolated_mic_self_wins_over_scoped_guest_assignment() {
    let participants = ["self".to_string()];
    let mut engine = LiveTranscriptEngine::with_speaker_assignments(
        "deepgram",
        &participants,
        Some("self"),
        vec![IdentityAssignment {
            human_id: "guest".to_string(),
            scope: anlg_transcript::IdentityScope::ChannelSpeaker {
                channel: anlg_transcript::ChannelProfile::DirectMic,
                speaker_index: 0,
            },
        }],
        true,
        0,
    );

    let update = engine
        .process(&transcript_response_at(
            "hello there",
            words_from_text("hello there", 0.0, 1.0),
            true,
            0,
            0.0,
            1.0,
        ))
        .expect("update");
    let segments = update.segment_delta.expect("segments").upserts;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].key.speaker_human_id.as_deref(), Some("self"));
}

#[test]
fn live_transcript_delta_keeps_speaker_index_on_words() {
    let delta = TranscriptDelta {
        new_words: vec![FinalizedWord {
            id: "word-1".to_string(),
            text: "hello".to_string(),
            start_ms: 0,
            end_ms: 100,
            channel: 0,
            state: anlg_transcript::WordState::Final,
            speaker_index: Some(1),
        }],
        replaced_ids: vec!["replaced".to_string()],
        partials: vec![PartialWord {
            text: "world".to_string(),
            start_ms: 100,
            end_ms: 200,
            channel: 1,
            speaker_index: Some(2),
        }],
    };

    let converted: LiveTranscriptDelta = delta.into();
    assert_eq!(converted.new_words[0].speaker_index, Some(1));
    assert_eq!(converted.partials[0].speaker_index, Some(2));
    assert_eq!(converted.replaced_ids, vec!["replaced"]);
}

#[test]
fn nari_completed_utterances_finalize_immediately_without_waiting_for_flush() {
    let mut engine = LiveTranscriptEngine::new("nari", &[], None);
    for (start, text) in [(0.0, "First answer"), (1.0, "Second answer")] {
        let preview = transcript_response_at(
            "provisional",
            vec![word("provisional", start, start + 1.0)],
            false,
            0,
            start,
            1.0,
        );
        assert!(
            engine
                .process(&preview)
                .unwrap()
                .transcript_delta
                .new_words
                .is_empty()
        );
        let completed = transcript_response_at(
            text,
            vec![word(text, start, start + 1.0)],
            true,
            0,
            start,
            1.0,
        );
        let update = engine
            .process(&completed)
            .expect("completed utterance delta");
        assert_eq!(update.transcript_delta.new_words.len(), 1);
        assert_eq!(update.transcript_delta.new_words[0].text.trim(), text);
        assert!(update.transcript_delta.partials.is_empty());
        assert!(engine.process(&completed).is_none());
    }
    assert!(engine.flush().is_none());
}

#[test]
fn nari_empty_final_clears_only_its_preview_and_never_persists_unconfirmed_text() {
    let mut engine = LiveTranscriptEngine::new("nari", &[], None);
    let first = transcript_response_at(
        "discard this",
        vec![word("discard this", 0.0, 1.0)],
        false,
        0,
        0.0,
        1.0,
    );
    engine.process(&first).unwrap();
    let second = transcript_response_at(
        "still pending",
        vec![word("still pending", 2.0, 3.0)],
        false,
        0,
        2.0,
        1.0,
    );
    engine.process(&second).unwrap();
    let empty = transcript_response_at("", vec![], true, 0, 0.0, 1.0);
    let update = engine.process(&empty).unwrap();
    assert!(update.transcript_delta.new_words.is_empty());
    assert_eq!(update.transcript_delta.partials.len(), 1);
    assert_eq!(update.transcript_delta.partials[0].text, "still pending");
    let flushed = engine.flush();
    assert!(flushed.is_none_or(|update| update.transcript_delta.new_words.is_empty()));
}

#[test]
fn elevenlabs_scribe_v3_live_unaligned_partial_does_not_duplicate_finalized_words() {
    use owhisper_client::{ElevenLabsAdapter, RealtimeSttAdapter};
    use owhisper_interface::ListenParams;

    let run_frames = |provider: &str, frames: &[&str]| {
        let adapter = ElevenLabsAdapter::default();
        let _ = adapter.build_ws_url(
            "https://api.elevenlabs.io",
            &ListenParams {
                model: Some("scribe_v3_live".to_string()),
                ..Default::default()
            },
            1,
        );

        let mut engine = LiveTranscriptEngine::new(provider, &[], None);
        let mut finalized = Vec::new();
        let mut partial_snapshots = Vec::new();

        for frame in frames {
            for response in adapter.parse_response(frame) {
                if let Some(update) = engine.process(&response) {
                    if !update.transcript_delta.partials.is_empty() {
                        partial_snapshots.push(
                            update
                                .transcript_delta
                                .partials
                                .iter()
                                .map(|w| (w.text.clone(), w.start_ms, w.end_ms))
                                .collect::<Vec<_>>(),
                        );
                    }
                    finalized.extend(update.transcript_delta.new_words);
                }
            }
        }
        if let Some(update) = engine.flush() {
            assert!(update.transcript_delta.partials.is_empty());
            finalized.extend(update.transcript_delta.new_words);
        }

        (finalized, partial_snapshots)
    };

    // Unchanged-timing case: unaligned partial words are omitted while aligned preview words
    // render live and finalize once with diarized speakers.
    let unchanged_frames = [
        r#"{"message_type":"session_started","session_id":"s1","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "partial_transcript",
            "text": "Hello there",
            "words": [
                {"text": "Hello", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"},
                {"text": " ", "start": null, "end": null, "type": "spacing", "speaker_id": null},
                {"text": "there", "start": null, "end": null, "type": "word", "speaker_id": null}
            ]
        }"#,
        r#"{"message_type":"committed_transcript","segment_index":0,"text":"Hello there."}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Hello there.",
            "words": [
                {"text": "Hello", "start": 0.1, "end": 0.4, "type": "word"},
                {"text": "there.", "start": 0.5, "end": 0.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Hello there.",
            "language_code": "en",
            "words": [
                {"text": "Hello", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"},
                {"text": " ", "start": 0.4, "end": 0.5, "type": "spacing", "speaker_id": "speaker_0"},
                {"text": "there.", "start": 0.5, "end": 0.9, "type": "word", "speaker_id": "speaker_1"}
            ]
        }"#,
    ];

    let (finalized, partial_snapshots) = run_frames("elevenlabs", &unchanged_frames);
    assert_eq!(
        partial_snapshots.first().map(Vec::as_slice),
        Some(&[("Hello".to_string(), 100, 400)][..]),
    );
    let texts: Vec<&str> = finalized.iter().map(|w| w.text.as_str()).collect();
    let speakers: Vec<Option<i32>> = finalized.iter().map(|w| w.speaker_index).collect();
    assert_eq!(texts, vec!["Hello", " there."]);
    assert_eq!(texts.concat().trim(), "Hello there.");
    assert_eq!(speakers, vec![Some(0), Some(1)]);

    // Timestamp-revision case: partial at 0.1-0.4 followed directly by confirmed segment at 0.5-0.9
    // must keep the partial provisional (both direct and via the anarlog proxy) and emit
    // only the confirmed word at 0.5-0.9.
    let revised_forward_frames = [
        r#"{"message_type":"session_started","session_id":"s2","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "partial_transcript",
            "text": "Hello.",
            "words": [
                {"text": "Hello.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Hello.",
            "language_code": "en",
            "words": [
                {"text": "Hello.", "start": 0.5, "end": 0.9, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let (finalized, partial_snapshots) = run_frames(provider, &revised_forward_frames);
        assert_eq!(
            partial_snapshots,
            vec![vec![("Hello.".to_string(), 100, 400)]],
            "provider={provider}: aligned partial should remain visible as a live preview"
        );
        assert_eq!(finalized.len(), 1, "provider={provider}");
        assert_eq!(finalized[0].text, "Hello.");
        assert_eq!(finalized[0].start_ms, 500);
        assert_eq!(finalized[0].end_ms, 900);
        assert_eq!(finalized[0].speaker_index, Some(0));
    }

    // Partial-to-partial revision followed by backward final revision: a later partial at 0.5-0.9
    // replaces the 0.1-0.4 preview without duplicating, and a final moving earlier to 0.1-0.4
    // clears the stale 0.5-0.9 preview and finalizes only the confirmed span.
    let revised_snapshot_and_backward_frames = [
        r#"{"message_type":"session_started","session_id":"s3","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "partial_transcript",
            "text": "Hello.",
            "words": [
                {"text": "Hello.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Hello.",
            "words": [
                {"text": "Hello.", "start": 0.5, "end": 0.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Hello.",
            "language_code": "en",
            "words": [
                {"text": "Hello.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let (finalized, partial_snapshots) =
            run_frames(provider, &revised_snapshot_and_backward_frames);
        assert_eq!(
            partial_snapshots,
            vec![
                vec![("Hello.".to_string(), 100, 400)],
                vec![("Hello.".to_string(), 500, 900)],
            ],
            "provider={provider}: revised partial should replace live preview without duplicating"
        );
        assert_eq!(finalized.len(), 1, "provider={provider}");
        assert_eq!(finalized[0].text, "Hello.");
        assert_eq!(finalized[0].start_ms, 100);
        assert_eq!(finalized[0].end_ms, 400);
        assert_eq!(finalized[0].speaker_index, Some(0));
    }
}

#[test]
fn elevenlabs_scribe_v3_live_saves_committed_words_at_stop_when_diarization_misses_deadline() {
    use owhisper_client::{ElevenLabsAdapter, RealtimeSttAdapter};
    use owhisper_interface::ListenParams;

    let run_until_stop = |provider: &str, frames: &[&str]| {
        let adapter = ElevenLabsAdapter::default();
        let _ = adapter.build_ws_url(
            "https://api.elevenlabs.io",
            &ListenParams {
                model: Some("scribe_v3_live".to_string()),
                ..Default::default()
            },
            1,
        );

        let mut engine = LiveTranscriptEngine::new(provider, &[], None);
        let mut finalized = Vec::new();
        for frame in frames {
            for response in adapter.parse_response(frame) {
                if let Some(update) = engine.process(&response) {
                    finalized.extend(update.transcript_delta.new_words);
                }
            }
        }
        if let Some(update) = engine.flush() {
            assert!(update.transcript_delta.partials.is_empty());
            finalized.extend(update.transcript_delta.new_words);
        }
        finalized
    };

    // Case 1: Timestamped commit arrives before stop, followed by a speculative preview,
    // and the diarized follow-up misses the stop deadline -> committed words persist
    // without claiming speaker labels while the speculative preview is discarded.
    let stop_without_diarization_frames = [
        r#"{"message_type":"session_started","session_id":"s4","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "See you tomorrow.",
            "words": [
                {"text": "See", "start": 0.1, "end": 0.3, "type": "word"},
                {"text": "you", "start": 0.35, "end": 0.55, "type": "word"},
                {"text": "tomorrow.", "start": 0.6, "end": 0.95, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "partial_transcript",
            "text": "Wait",
            "words": [
                {"text": "Wait", "start": 1.1, "end": 1.3, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &stop_without_diarization_frames);
        let texts: Vec<&str> = finalized.iter().map(|w| w.text.as_str()).collect();
        let speakers: Vec<Option<i32>> = finalized.iter().map(|w| w.speaker_index).collect();
        assert_eq!(
            texts,
            vec!["See", " you", " tomorrow."],
            "provider={provider}"
        );
        assert_eq!(speakers, vec![None, None, None], "provider={provider}");
    }

    // Case 2: Segment 0 commits without a diarized follow-up, then Segment 1 finalizes with
    // diarization -> Segment 0 is promoted without speakers and Segment 1 keeps its speaker.
    let skipped_diarization_mid_session_frames = [
        r#"{"message_type":"session_started","session_id":"s5","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "First line.",
            "words": [
                {"text": "First", "start": 0.1, "end": 0.4, "type": "word"},
                {"text": "line.", "start": 0.45, "end": 0.8, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "Second.",
            "language_code": "en",
            "words": [
                {"text": "Second.", "start": 1.2, "end": 1.6, "type": "word", "speaker_id": "speaker_1"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &skipped_diarization_mid_session_frames);
        let texts: Vec<&str> = finalized.iter().map(|w| w.text.as_str()).collect();
        let speakers: Vec<Option<i32>> = finalized.iter().map(|w| w.speaker_index).collect();
        assert_eq!(
            texts,
            vec!["First", " line.", "Second."],
            "provider={provider}"
        );
        assert_eq!(speakers, vec![None, None, Some(1)], "provider={provider}");
    }

    // Case 3: Same skipped-diarization sequence with `segment_index` omitted from both frames ->
    // earlier unindexed commit is promoted instead of silently dropped.
    let unindexed_skipped_diarization_frames = [
        r#"{"message_type":"session_started","session_id":"s6","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "First line.",
            "words": [
                {"text": "First", "start": 0.1, "end": 0.4, "type": "word"},
                {"text": "line.", "start": 0.45, "end": 0.8, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Second.",
            "language_code": "en",
            "words": [
                {"text": "Second.", "start": 1.2, "end": 1.6, "type": "word", "speaker_id": "speaker_1"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &unindexed_skipped_diarization_frames);
        let texts: Vec<&str> = finalized.iter().map(|w| w.text.as_str()).collect();
        let speakers: Vec<Option<i32>> = finalized.iter().map(|w| w.speaker_index).collect();
        assert_eq!(
            texts,
            vec!["First", " line.", "Second."],
            "provider={provider}"
        );
        assert_eq!(speakers, vec![None, None, Some(1)], "provider={provider}");
    }

    // Case 4: Provider-indexed commit followed by a backward-revised diarized follow-up with the
    // matching `segment_index` replaces the first commit without duplicating it, while a genuinely
    // distinct later pending commit still survives through stop.
    let indexed_backward_revision_with_later_commit_frames = [
        r#"{"message_type":"session_started","session_id":"s7","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Hello.",
            "words": [
                {"text": "Hello.", "start": 0.5, "end": 0.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Later.",
            "words": [
                {"text": "Later.", "start": 1.5, "end": 1.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Hello.",
            "language_code": "en",
            "words": [
                {"text": "Hello.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];

    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(
            provider,
            &indexed_backward_revision_with_later_commit_frames,
        );
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![("Hello.", 100, 400, Some(0)), ("Later.", 1500, 1900, None)],
            "provider={provider}"
        );
    }

    // Case 5: Repeated text ("Yes.") across two pending commits matches the overlapping second
    // utterance instead of replacing the first.
    let repeated_text_frames = [
        r#"{"message_type":"session_started","session_id":"s8","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Yes.",
            "words": [{"text": "Yes.", "start": 0.1, "end": 0.3, "type": "word"}]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Yes.",
            "words": [{"text": "Yes.", "start": 0.9, "end": 1.1, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Yes.",
            "language_code": "en",
            "words": [{"text": "Yes.", "start": 0.9, "end": 1.1, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &repeated_text_frames);
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![("Yes.", 100, 300, None), ("Yes.", 900, 1100, Some(1))],
            "provider={provider}"
        );
    }

    // Case 6: Unindexed diarized-only segment 0 followed by unindexed commit + indexed final
    // for segment 1 must not invent a colliding index or duplicate segment 1.
    let unindexed_then_indexed_frames = [
        r#"{"message_type":"session_started","session_id":"s9","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Zero.",
            "language_code": "en",
            "words": [{"text": "Zero.", "start": 0.1, "end": 0.3, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "One.",
            "words": [{"text": "One.", "start": 1.0, "end": 1.4, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "One.",
            "language_code": "en",
            "words": [{"text": "One.", "start": 1.0, "end": 1.4, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &unindexed_then_indexed_frames);
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![("Zero.", 100, 300, Some(0)), ("One.", 1000, 1400, Some(1))],
            "provider={provider}"
        );
    }

    // Case 7: Touching boundary timestamp (0.1-0.8 then 0.8-1.2) does not count as overlap, so
    // the earlier indexed commit is promoted instead of discarded.
    let boundary_touching_frames = [
        r#"{"message_type":"session_started","session_id":"s10","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "First.",
            "words": [{"text": "First.", "start": 0.1, "end": 0.8, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Second.",
            "language_code": "en",
            "words": [{"text": "Second.", "start": 0.8, "end": 1.2, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &boundary_touching_frames);
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![("First.", 100, 800, None), ("Second.", 800, 1200, Some(1))],
            "provider={provider}"
        );
    }

    // Case 8: Delayed earlier unindexed diarized final without a matching pending commit leaves
    // a later pending commit intact until stop.
    let delayed_earlier_final_frames = [
        r#"{"message_type":"session_started","session_id":"s11","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Next topic.",
            "words": [
                {"text": "Next", "start": 1.5, "end": 1.7, "type": "word"},
                {"text": "topic.", "start": 1.75, "end": 1.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Moving on.",
            "language_code": "en",
            "words": [
                {"text": "Moving", "start": 0.1, "end": 0.25, "type": "word", "speaker_id": "speaker_0"},
                {"text": "on.", "start": 0.28, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &delayed_earlier_final_frames);
        let texts: Vec<&str> = finalized.iter().map(|w| w.text.as_str()).collect();
        let speakers: Vec<Option<i32>> = finalized.iter().map(|w| w.speaker_index).collect();
        assert_eq!(
            texts,
            vec!["Moving", " on.", "Next", " topic."],
            "provider={provider}"
        );
        assert_eq!(
            speakers,
            vec![Some(0), Some(0), None, None],
            "provider={provider}"
        );
    }

    // Case 9: Delayed earlier diarized final repeating a later pending utterance across disjoint
    // spans (both indexed without a matching pending index and unindexed) must not discard the
    // later pending utterance before stop.
    let delayed_repeated_phrase_indexed_frames = [
        r#"{"message_type":"session_started","session_id":"s12","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Yes.",
            "words": [{"text": "Yes.", "start": 1.5, "end": 1.9, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Yes.",
            "language_code": "en",
            "words": [{"text": "Yes.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    let delayed_repeated_phrase_unindexed_frames = [
        r#"{"message_type":"session_started","session_id":"s13","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Yes.",
            "words": [{"text": "Yes.", "start": 1.5, "end": 1.9, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Yes.",
            "language_code": "en",
            "words": [{"text": "Yes.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    for (label, frames) in [
        ("indexed", &delayed_repeated_phrase_indexed_frames[..]),
        ("unindexed", &delayed_repeated_phrase_unindexed_frames[..]),
    ] {
        for provider in ["elevenlabs", "anarlog"] {
            let finalized = run_until_stop(provider, frames);
            let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
                .collect();
            assert_eq!(
                summary,
                vec![("Yes.", 100, 400, Some(0)), ("Yes.", 1500, 1900, None)],
                "case={label} provider={provider}"
            );
        }
    }

    // Case 10: Touching boundary (First 100-800ms + Second 800-1200ms) retains Second when
    // First's diarized final arrives and preserves Second on stop.
    let touching_later_pending_frames = [
        r#"{"message_type":"session_started","session_id":"s14","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "First.",
            "words": [{"text": "First.", "start": 0.1, "end": 0.8, "type": "word"}]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Second.",
            "words": [{"text": "Second.", "start": 0.8, "end": 1.2, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "First.",
            "language_code": "en",
            "words": [{"text": "First.", "start": 0.1, "end": 0.8, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &touching_later_pending_frames);
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![("First.", 100, 800, Some(0)), ("Second.", 800, 1200, None)],
            "provider={provider}"
        );
    }

    // Case 11: Backward-retimed indexed final shifting before an older unindexed pending commit
    // keeps the older commit pending (rather than promoting it ahead of the watermark) so its
    // delayed diarized final replaces it once with its speaker label.
    let backward_retimed_before_older_unindexed_frames = [
        r#"{"message_type":"session_started","session_id":"s15","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "First.",
            "words": [{"text": "First.", "start": 0.3, "end": 0.45, "type": "word"}]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Second.",
            "words": [{"text": "Second.", "start": 0.5, "end": 0.9, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "Second.",
            "language_code": "en",
            "words": [{"text": "Second.", "start": 0.1, "end": 0.2, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "First.",
            "language_code": "en",
            "words": [{"text": "First.", "start": 0.3, "end": 0.45, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &backward_retimed_before_older_unindexed_frames);
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Second.", 100, 200, Some(1)),
                ("First.", 300, 450, Some(0))
            ],
            "provider={provider}"
        );
    }

    // Case 12: A matched final whose retimed span overlaps a distinct unindexed pending commit
    // keeps the distinct commit whole (so its delayed final can still replace it, or stop flushes
    // it intact) instead of dropping or splitting it.
    let matched_final_overlapping_distinct_unindexed_frames = [
        r#"{"message_type":"session_started","session_id":"s16","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Other two.",
            "words": [
                {"text": "Other", "start": 0.3, "end": 0.5, "type": "word"},
                {"text": "two.", "start": 0.75, "end": 0.9, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Matched.",
            "words": [{"text": "Matched.", "start": 1.0, "end": 1.2, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "Matched.",
            "language_code": "en",
            "words": [{"text": "Matched.", "start": 0.4, "end": 0.6, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(
            provider,
            &matched_final_overlapping_distinct_unindexed_frames,
        );
        let mut summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        summary.sort_by_key(|&(_, start_ms, end_ms, _)| (start_ms, end_ms));
        assert_eq!(
            summary,
            vec![
                ("Other", 300, 500, None),
                ("Matched.", 400, 600, Some(1)),
                (" two.", 750, 900, None),
            ],
            "provider={provider}"
        );
    }

    // Case 13: An earlier indexed pending commit extending past a backward-retimed later final
    // stays whole (without advancing the watermark past `final_end`), so both new speech and the
    // earlier commit's delayed final (even with words retimed across the watermark) emit once.
    let overlapping_earlier_indexed_delayed_final_frames = [
        r#"{"message_type":"session_started","session_id":"s17","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Early middle late.",
            "words": [
                {"text": "Early", "start": 0.3, "end": 0.5, "type": "word"},
                {"text": "middle", "start": 0.55, "end": 0.7, "type": "word"},
                {"text": "late.", "start": 0.72, "end": 0.8, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Retimed.",
            "words": [{"text": "Retimed.", "start": 0.9, "end": 1.1, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "Retimed.",
            "language_code": "en",
            "words": [{"text": "Retimed.", "start": 0.1, "end": 0.55, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Early middle late.",
            "language_code": "en",
            "words": [
                {"text": "Early", "start": 0.3, "end": 0.57, "type": "word", "speaker_id": "speaker_0"},
                {"text": "middle", "start": 0.45, "end": 0.54, "type": "word", "speaker_id": "speaker_0"},
                {"text": "late.", "start": 0.72, "end": 0.8, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 2,
            "text": "Fresh.",
            "language_code": "en",
            "words": [{"text": "Fresh.", "start": 0.85, "end": 0.95, "type": "word", "speaker_id": "speaker_2"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &overlapping_earlier_indexed_delayed_final_frames);
        let mut summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        summary.sort_by_key(|&(_, start_ms, end_ms, _)| (start_ms, end_ms));
        assert_eq!(
            summary,
            vec![
                ("Retimed.", 100, 550, Some(1)),
                ("Early", 300, 570, Some(0)),
                (" middle", 450, 540, Some(0)),
                (" late.", 720, 800, Some(0)),
                ("Fresh.", 850, 950, Some(2)),
            ],
            "provider={provider}"
        );
    }

    // Case 14: An unindexed diarized-only frame overlapping an earlier indexed commit that
    // survived a different indexed final must not claim or erase that earlier commit.
    let unindexed_diarized_does_not_erase_survived_indexed_frames = [
        r#"{"message_type":"session_started","session_id":"s18","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Early late.",
            "words": [
                {"text": "Early", "start": 0.3, "end": 0.5, "type": "word"},
                {"text": "late.", "start": 0.6, "end": 0.8, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Retimed.",
            "words": [{"text": "Retimed.", "start": 0.9, "end": 1.1, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 1,
            "text": "Retimed.",
            "language_code": "en",
            "words": [{"text": "Retimed.", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Fresh.",
            "language_code": "en",
            "words": [{"text": "Fresh.", "start": 0.45, "end": 0.85, "type": "word", "speaker_id": "speaker_2"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(
            provider,
            &unindexed_diarized_does_not_erase_survived_indexed_frames,
        );
        let mut summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        summary.sort_by_key(|&(_, start_ms, end_ms, _)| (start_ms, end_ms));
        assert_eq!(
            summary,
            vec![
                ("Retimed.", 100, 400, Some(1)),
                ("Early", 300, 500, None),
                ("Fresh.", 450, 850, Some(2)),
                (" late.", 600, 800, None),
            ],
            "provider={provider}"
        );
    }

    // Case 15: An unmatched unindexed final spanning across two unindexed pending commits
    // resolves overlap at word granularity, preserving uncovered words on both sides through stop,
    // and a delayed diarized follow-up for the trimmed commit labels only its unresolved suffix.
    let unmatched_unindexed_overlapping_two_commits_frames = [
        r#"{"message_type":"session_started","session_id":"s19","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Before overlap.",
            "words": [
                {"text": "Before", "start": 0.1, "end": 0.35, "type": "word"},
                {"text": "overlap.", "start": 0.5, "end": 0.8, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Mid after.",
            "words": [
                {"text": "Mid", "start": 0.8, "end": 0.95, "type": "word"},
                {"text": "after.", "start": 1.1, "end": 1.2, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Spoken.",
            "language_code": "en",
            "words": [{"text": "Spoken.", "start": 0.45, "end": 1.0, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    let unmatched_unindexed_with_late_diarized_followup_frames = [
        unmatched_unindexed_overlapping_two_commits_frames[0],
        unmatched_unindexed_overlapping_two_commits_frames[1],
        unmatched_unindexed_overlapping_two_commits_frames[2],
        unmatched_unindexed_overlapping_two_commits_frames[3],
        r#"{
            "message_type": "diarized_transcript",
            "text": "Mid after.",
            "language_code": "en",
            "words": [
                {"text": "Mid", "start": 0.8, "end": 0.95, "type": "word", "speaker_id": "speaker_2"},
                {"text": "after.", "start": 1.1, "end": 1.2, "type": "word", "speaker_id": "speaker_2"}
            ]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(
            provider,
            &unmatched_unindexed_overlapping_two_commits_frames,
        );
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Before", 100, 350, None),
                ("Spoken.", 450, 1000, Some(1)),
                (" after.", 1100, 1200, None),
            ],
            "stop-only provider={provider}"
        );

        let finalized_with_followup = run_until_stop(
            provider,
            &unmatched_unindexed_with_late_diarized_followup_frames,
        );
        let followup_summary: Vec<(&str, i64, i64, Option<i32>)> = finalized_with_followup
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            followup_summary,
            vec![
                ("Before", 100, 350, None),
                ("Spoken.", 450, 1000, Some(1)),
                (" after.", 1100, 1200, Some(2)),
            ],
            "late-followup provider={provider}"
        );
    }

    // Case 16: Mixed-index single candidate with identical timestamps replaces a completely
    // corrected word ("Four." -> "Ford.") in both directions without duplicating the stale word.
    let mixed_index_commit_indexed_frames = [
        r#"{"message_type":"session_started","session_id":"s20","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Four.",
            "words": [{"text": "Four.", "start": 0.3, "end": 0.6, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Ford.",
            "language_code": "en",
            "words": [{"text": "Ford.", "start": 0.3, "end": 0.6, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    let mixed_index_final_indexed_frames = [
        r#"{"message_type":"session_started","session_id":"s21","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "text": "Four.",
            "words": [{"text": "Four.", "start": 0.3, "end": 0.6, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "segment_index": 0,
            "text": "Ford.",
            "language_code": "en",
            "words": [{"text": "Ford.", "start": 0.3, "end": 0.6, "type": "word", "speaker_id": "speaker_0"}]
        }"#,
    ];
    for (label, frames) in [
        ("commit_indexed", &mixed_index_commit_indexed_frames[..]),
        ("final_indexed", &mixed_index_final_indexed_frames[..]),
    ] {
        for provider in ["elevenlabs", "anarlog"] {
            let finalized = run_until_stop(provider, frames);
            let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
                .collect();
            assert_eq!(
                summary,
                vec![("Ford.", 300, 600, Some(0))],
                "case={label} provider={provider}"
            );
        }
    }

    // Case 17: A unique shared-word match replaces its commit even when its revised end slightly
    // overlaps an unrelated neighboring commit with no shared words.
    let shared_word_with_unrelated_neighbor_overlap_frames = [
        r#"{"message_type":"session_started","session_id":"s22","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Call Four",
            "words": [
                {"text": "Call", "start": 0.3, "end": 0.45, "type": "word"},
                {"text": "Four", "start": 0.46, "end": 0.6, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 1,
            "text": "Tomorrow",
            "words": [{"text": "Tomorrow", "start": 0.6, "end": 0.85, "type": "word"}]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Call Ford",
            "language_code": "en",
            "words": [
                {"text": "Call", "start": 0.3, "end": 0.46, "type": "word", "speaker_id": "speaker_0"},
                {"text": "Ford", "start": 0.47, "end": 0.62, "type": "word", "speaker_id": "speaker_0"}
            ]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(
            provider,
            &shared_word_with_unrelated_neighbor_overlap_frames,
        );
        let summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Call", 300, 460, Some(0)),
                (" Ford", 470, 620, Some(0)),
                ("Tomorrow", 600, 850, None),
            ],
            "provider={provider}"
        );
    }

    // Case 18: A different-text mixed-index final with a nonidentical span must not whole-commit
    // replace an indexed commit and erase uncovered leading speech ("Wait" at 300-400 ms).
    let nonidentical_different_text_mixed_index_frames = [
        r#"{"message_type":"session_started","session_id":"s23","config":{"model_id":"scribe_v3_live","diarize":true}}"#,
        r#"{
            "message_type": "committed_transcript_with_timestamps",
            "segment_index": 0,
            "text": "Wait please",
            "words": [
                {"text": "Wait", "start": 0.3, "end": 0.4, "type": "word"},
                {"text": "please", "start": 0.5, "end": 1.0, "type": "word"}
            ]
        }"#,
        r#"{
            "message_type": "diarized_transcript",
            "text": "Different.",
            "language_code": "en",
            "words": [{"text": "Different.", "start": 0.42, "end": 1.0, "type": "word", "speaker_id": "speaker_1"}]
        }"#,
    ];
    for provider in ["elevenlabs", "anarlog"] {
        let finalized = run_until_stop(provider, &nonidentical_different_text_mixed_index_frames);
        let mut summary: Vec<(&str, i64, i64, Option<i32>)> = finalized
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms, w.speaker_index))
            .collect();
        summary.sort_by_key(|&(_, start_ms, end_ms, _)| (start_ms, end_ms));
        assert_eq!(
            summary,
            vec![
                ("Wait", 300, 400, None),
                ("Different.", 420, 1000, Some(1)),
                (" please", 500, 1000, None),
            ],
            "provider={provider}"
        );
    }
}
