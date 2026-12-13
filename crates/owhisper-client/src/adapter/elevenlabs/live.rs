use std::collections::HashMap;

use anlg_ws_client::client::Message;
use owhisper_interface::ListenParams;
use owhisper_interface::stream::{
    Alternatives, Channel, Metadata, PENDING_COMMIT_EXTRA_KEY, PENDING_COMMIT_ID_EXTRA_KEY,
    PROVISIONAL_PARTIALS_EXTRA_KEY, SEGMENT_INDEX_EXTRA_KEY, StreamResponse,
};
use serde::{Deserialize, Serialize};

use super::{ElevenLabsAdapter, ElevenLabsWord, SegmentCorrelation, deserialize_null_default};
use crate::adapter::RealtimeSttAdapter;
use crate::adapter::parsing::{WordBuilder, calculate_time_span};

impl RealtimeSttAdapter for ElevenLabsAdapter {
    fn fork_session(&self) -> Self {
        let forked = Self::default();
        forked.set_diarize_enabled(self.diarize_enabled());
        forked
    }

    fn provider_name(&self) -> &'static str {
        "elevenlabs"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        _model: Option<&str>,
    ) -> bool {
        ElevenLabsAdapter::is_supported_languages_live(languages)
    }

    fn supports_native_multichannel(&self) -> bool {
        false
    }

    fn build_ws_url(&self, api_base: &str, params: &ListenParams, _channels: u8) -> url::Url {
        let (mut url, existing_params) = Self::build_ws_url_from_base(api_base);

        {
            let mut query_pairs = url.query_pairs_mut();

            for (key, value) in &existing_params {
                query_pairs.append_pair(key, value);
            }

            let model = Self::resolve_live_model(params.model.as_deref());
            let diarize = Self::supports_live_diarization(model);
            self.set_diarize_enabled(diarize);

            query_pairs.append_pair("model_id", model);

            let audio_format = format!("pcm_{}", params.sample_rate);
            query_pairs.append_pair("audio_format", &audio_format);

            query_pairs.append_pair("include_timestamps", "true");

            query_pairs.append_pair("commit_strategy", "vad");

            if diarize {
                query_pairs.append_pair("diarize", "true");
            }

            if let Some(lang) = params.languages.first() {
                query_pairs.append_pair("language_code", lang.iso639().code());
            }
        }

        url
    }

    fn build_auth_header(&self, api_key: Option<&str>) -> Option<(&'static str, String)> {
        api_key.map(|key| ("xi-api-key", key.to_string()))
    }

    fn keep_alive_message(&self) -> Option<Message> {
        None
    }

    fn initial_message(
        &self,
        _api_key: Option<&str>,
        _params: &ListenParams,
        _channels: u8,
    ) -> Option<Message> {
        None
    }

    fn audio_to_message(&self, audio: bytes::Bytes) -> Message {
        let chunk = AudioChunk {
            message_type: "input_audio_chunk",
            audio_base_64: base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &audio,
            ),
        };
        let json = serde_json::to_string(&chunk).unwrap();
        Message::Text(json.into())
    }

    fn finalize_message(&self) -> Message {
        Message::Text(r#"{"message_type":"commit"}"#.into())
    }

    fn parse_response(&self, raw: &str) -> Vec<StreamResponse> {
        let msg: ElevenLabsMessage = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(_e) => {
                tracing::warn!(
                    error.type = "invalid_provider_payload",
                    anarlog.payload.size_bytes = raw.len() as u64,
                    "elevenlabs_json_parse_failed"
                );
                return vec![];
            }
        };

        match msg {
            ElevenLabsMessage::SessionStarted { config, .. } => {
                self.clear_session_state();
                if let Some(diarize) = config
                    .as_ref()
                    .and_then(|c| c.get("diarize"))
                    .and_then(serde_json::Value::as_bool)
                {
                    self.set_diarize_enabled(diarize);
                }
                tracing::debug!("elevenlabs_session_started");
                vec![]
            }
            ElevenLabsMessage::PartialTranscript { text, words } => {
                if text.is_empty() && words.is_empty() {
                    return vec![];
                }
                self.build_response(
                    &text,
                    words,
                    None,
                    false,
                    false,
                    false,
                    NonFinalKind::ProvisionalPreview,
                    SegmentCorrelation::default(),
                )
                .into_iter()
                .collect()
            }
            ElevenLabsMessage::CommittedTranscript {
                text,
                segment_index,
            } => {
                if text.is_empty() {
                    return vec![];
                }
                let is_final = !self.diarize_enabled();
                self.build_response(
                    &text,
                    vec![],
                    None,
                    is_final,
                    is_final,
                    false,
                    NonFinalKind::ProvisionalPreview,
                    SegmentCorrelation {
                        segment_index,
                        pending_commit_id: None,
                    },
                )
                .into_iter()
                .collect()
            }
            ElevenLabsMessage::CommittedTranscriptWithTimestamps {
                text,
                words,
                language_code,
                segment_index,
            } => {
                if text.is_empty() && words.is_empty() {
                    return vec![];
                }
                // When live diarization is active, ElevenLabs sends a separate
                // `diarized_transcript` right after commit with final speaker IDs.
                // Keep un-diarized timestamped commits non-final as pending commits so
                // the diarized follow-up can replace them while open, while checkpoint/stop
                // still persists the committed words if diarization misses the deadline.
                let has_speakers = words.iter().any(|w| {
                    w.speaker_id
                        .as_deref()
                        .and_then(|id| self.resolve_speaker_id(id))
                        .is_some()
                });
                let is_final = !self.diarize_enabled() || has_speakers;
                let span_ms = Self::word_span_ms(&words);
                let correlation_text = Self::correlation_text(&text, &words);
                let correlation = if is_final {
                    self.correlate_final_segment(segment_index, &correlation_text, span_ms)
                } else {
                    self.track_pending_commit(segment_index, &correlation_text, span_ms)
                };
                self.build_response(
                    &text,
                    words,
                    language_code,
                    is_final,
                    is_final,
                    false,
                    NonFinalKind::PendingCommit,
                    correlation,
                )
                .into_iter()
                .collect()
            }
            ElevenLabsMessage::DiarizedTranscript {
                text,
                words,
                language_code,
                segment_index,
            } => {
                if text.is_empty() && words.is_empty() {
                    return vec![];
                }
                let span_ms = Self::word_span_ms(&words);
                let correlation_text = Self::correlation_text(&text, &words);
                let correlation =
                    self.correlate_final_segment(segment_index, &correlation_text, span_ms);
                self.build_response(
                    &text,
                    words,
                    language_code,
                    true,
                    true,
                    false,
                    NonFinalKind::ProvisionalPreview,
                    correlation,
                )
                .into_iter()
                .collect()
            }
            ElevenLabsMessage::SpeakersMerged {
                from_speaker_id,
                to_speaker_id,
            } => {
                // Track chained merges in receive order so subsequent frames resolve
                // merged speaker IDs to the surviving speaker. Retroactively rewriting
                // already-finalized words requires a dedicated speaker-merge message in
                // StreamResponse and TranscriptDelta, which the current protocol does
                // not carry.
                self.record_speaker_merge(&from_speaker_id, &to_speaker_id);
                tracing::debug!(
                    from_speaker_id = %from_speaker_id,
                    to_speaker_id = %to_speaker_id,
                    "elevenlabs_speakers_merged"
                );
                vec![]
            }
            ElevenLabsMessage::Error {
                error_type,
                message,
            } => {
                crate::log_provider_failure("elevenlabs", &error_type, None, &message);
                vec![StreamResponse::ErrorResponse {
                    error_code: None,
                    error_message: format!("{}: {}", error_type, message),
                    provider: "elevenlabs".to_string(),
                }]
            }
            ElevenLabsMessage::Unknown => {
                tracing::debug!(
                    anarlog.payload.size_bytes = raw.len() as u64,
                    "elevenlabs_unknown_message"
                );
                vec![]
            }
        }
    }
}

#[derive(Serialize)]
struct AudioChunk<'a> {
    message_type: &'a str,
    audio_base_64: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "message_type")]
enum ElevenLabsMessage {
    #[serde(rename = "session_started")]
    SessionStarted {
        #[allow(dead_code)]
        session_id: String,
        #[serde(default)]
        config: Option<serde_json::Value>,
    },
    #[serde(rename = "partial_transcript")]
    PartialTranscript {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        words: Vec<ElevenLabsWord>,
    },
    #[serde(rename = "committed_transcript")]
    CommittedTranscript {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        text: String,
        #[serde(default)]
        #[allow(dead_code)]
        segment_index: Option<u64>,
    },
    #[serde(rename = "committed_transcript_with_timestamps")]
    CommittedTranscriptWithTimestamps {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        words: Vec<ElevenLabsWord>,
        #[serde(default)]
        language_code: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        segment_index: Option<u64>,
    },
    #[serde(rename = "diarized_transcript")]
    DiarizedTranscript {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        words: Vec<ElevenLabsWord>,
        #[serde(default)]
        language_code: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        segment_index: Option<u64>,
    },
    #[serde(rename = "speakers_merged")]
    SpeakersMerged {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        from_speaker_id: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        to_speaker_id: String,
    },
    #[serde(rename = "error")]
    Error {
        #[serde(default, rename = "type")]
        error_type: String,
        #[serde(default)]
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy)]
enum NonFinalKind {
    ProvisionalPreview,
    PendingCommit,
}

impl ElevenLabsAdapter {
    pub(crate) fn resolve_live_model(model: Option<&str>) -> &str {
        let default = crate::providers::Provider::ElevenLabs.default_live_model();
        match model {
            Some(m) if crate::providers::is_meta_model(m) => default,
            Some("scribe_v2") => "scribe_v2_realtime",
            Some("scribe_v3") => "scribe_v3_live",
            Some(m) => m,
            None => default,
        }
    }

    pub(crate) fn supports_live_diarization(model: &str) -> bool {
        model == "scribe_v3_live"
    }

    fn valid_word_span(word: &ElevenLabsWord) -> Option<(f64, f64)> {
        let (Some(start), Some(end)) = (word.start, word.end) else {
            return None;
        };
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start {
            return None;
        }
        Some((start, end))
    }

    fn correlation_text(text: &str, words: &[ElevenLabsWord]) -> String {
        if !text.trim().is_empty() {
            return text.to_string();
        }
        words
            .iter()
            .filter(|w| {
                w.word_type.as_deref().is_none_or(|t| t == "word") && !w.text.trim().is_empty()
            })
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn word_span_ms(words: &[ElevenLabsWord]) -> Option<(i64, i64)> {
        let mut min_start: Option<i64> = None;
        let mut max_end: Option<i64> = None;
        for word in words {
            if word.word_type.as_deref().is_some_and(|t| t != "word") || word.text.trim().is_empty()
            {
                continue;
            }
            let Some((start, end)) = Self::valid_word_span(word) else {
                continue;
            };
            let start_ms = (start * 1000.0).round() as i64;
            let end_ms = (end * 1000.0).round() as i64;
            min_start = Some(min_start.map_or(start_ms, |prev| prev.min(start_ms)));
            max_end = Some(max_end.map_or(end_ms, |prev| prev.max(end_ms)));
        }
        min_start.zip(max_end)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_response(
        &self,
        text: &str,
        words: Vec<ElevenLabsWord>,
        language_code: Option<String>,
        is_final: bool,
        speech_final: bool,
        from_finalize: bool,
        non_final_kind: NonFinalKind,
        correlation: SegmentCorrelation,
    ) -> Option<StreamResponse> {
        let word_tokens: Vec<&ElevenLabsWord> = words
            .iter()
            .filter(|w| {
                w.word_type.as_deref().is_none_or(|t| t == "word") && !w.text.trim().is_empty()
            })
            .collect();

        // Scribe v3 Live partials can mix aligned words with unaligned tokens that
        // have null timestamps. Omit unaligned partial words from timed words instead
        // of fabricating 0.0 timestamps, which ChannelState would sort ahead of
        // earlier speech and promote as duplicates on apply_final.
        let parsed_words: Vec<_> =
            if is_final || matches!(non_final_kind, NonFinalKind::PendingCommit) {
                let mut last_end = word_tokens
                    .iter()
                    .find_map(|w| Self::valid_word_span(w).map(|(start, _)| start));
                word_tokens
                    .into_iter()
                    .filter_map(|w| {
                        let (start, end) = if let Some(span) = Self::valid_word_span(w) {
                            last_end = Some(span.1);
                            span
                        } else {
                            let anchor = last_end?;
                            (anchor, anchor)
                        };
                        let speaker = w
                            .speaker_id
                            .as_deref()
                            .and_then(|id| self.resolve_speaker_id(id));
                        Some(
                            WordBuilder::new(&w.text)
                                .start(start)
                                .end(end)
                                .confidence(1.0)
                                .speaker(speaker)
                                .language(language_code.clone())
                                .build(),
                        )
                    })
                    .collect()
            } else {
                word_tokens
                    .into_iter()
                    .filter_map(|w| {
                        let (start, end) = Self::valid_word_span(w)?;
                        let speaker = w
                            .speaker_id
                            .as_deref()
                            .and_then(|id| self.resolve_speaker_id(id));
                        Some(
                            WordBuilder::new(&w.text)
                                .start(start)
                                .end(end)
                                .confidence(1.0)
                                .speaker(speaker)
                                .language(language_code.clone())
                                .build(),
                        )
                    })
                    .collect()
            };

        let (start, duration) = calculate_time_span(&parsed_words);
        let duration = duration.max(0.0);
        let transcript = if text.is_empty() {
            parsed_words
                .iter()
                .map(|w| w.word.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            text.to_string()
        };

        if transcript.is_empty() && parsed_words.is_empty() {
            return None;
        }

        let channel = Channel {
            alternatives: vec![Alternatives {
                transcript,
                words: parsed_words,
                confidence: 1.0,
                languages: language_code.into_iter().collect(),
            }],
        };

        let mut extra = HashMap::new();
        if !is_final {
            let key = match non_final_kind {
                NonFinalKind::ProvisionalPreview => PROVISIONAL_PARTIALS_EXTRA_KEY,
                NonFinalKind::PendingCommit => PENDING_COMMIT_EXTRA_KEY,
            };
            extra.insert(key.to_string(), serde_json::Value::Bool(true));
        }
        if let Some(index) = correlation.segment_index {
            extra.insert(
                SEGMENT_INDEX_EXTRA_KEY.to_string(),
                serde_json::Value::from(index),
            );
        }
        if let Some(commit_id) = correlation.pending_commit_id {
            extra.insert(
                PENDING_COMMIT_ID_EXTRA_KEY.to_string(),
                serde_json::Value::from(commit_id),
            );
        }
        let mut metadata = Metadata::default();
        if !extra.is_empty() {
            metadata.extra = Some(extra);
        }

        Some(StreamResponse::TranscriptResponse {
            is_final,
            speech_final,
            from_finalize,
            start,
            duration,
            channel,
            metadata,
            channel_index: vec![0, 1],
        })
    }
}

#[cfg(test)]
mod tests {
    use anlg_language::ISO639;
    use owhisper_interface::ListenParams;
    use owhisper_interface::stream::{
        PENDING_COMMIT_EXTRA_KEY, PROVISIONAL_PARTIALS_EXTRA_KEY, SEGMENT_INDEX_EXTRA_KEY,
        StreamResponse,
    };

    use super::ElevenLabsAdapter;
    use crate::adapter::RealtimeSttAdapter;
    use crate::test_utils::{UrlTestCase, run_url_test_cases};

    const API_BASE: &str = "https://api.elevenlabs.io";

    #[test]
    fn live_urls() {
        run_url_test_cases(
            &ElevenLabsAdapter::default(),
            API_BASE,
            &[
                UrlTestCase {
                    name: "default_params",
                    model: Some("scribe_v2"),
                    languages: &[ISO639::En],
                    contains: &[
                        "model_id=scribe_v2_realtime",
                        "audio_format=pcm_16000",
                        "include_timestamps=true",
                        "commit_strategy=vad",
                        "language_code=en",
                    ],
                    not_contains: &["diarize="],
                },
                UrlTestCase {
                    name: "scribe_v3_live_enables_diarize",
                    model: Some("scribe_v3_live"),
                    languages: &[ISO639::En],
                    contains: &[
                        "model_id=scribe_v3_live",
                        "audio_format=pcm_16000",
                        "include_timestamps=true",
                        "commit_strategy=vad",
                        "diarize=true",
                        "language_code=en",
                    ],
                    not_contains: &[],
                },
                UrlTestCase {
                    name: "scribe_v3_batch_model_maps_to_scribe_v3_live",
                    model: Some("scribe_v3"),
                    languages: &[],
                    contains: &[
                        "model_id=scribe_v3_live",
                        "diarize=true",
                        "include_timestamps=true",
                    ],
                    not_contains: &["language_code="],
                },
                UrlTestCase {
                    name: "with_language",
                    model: None,
                    languages: &[ISO639::Es],
                    contains: &[
                        "model_id=scribe_v3_live",
                        "diarize=true",
                        "language_code=es",
                    ],
                    not_contains: &["model_id=scribe_v2"],
                },
                UrlTestCase {
                    name: "empty_languages",
                    model: None,
                    languages: &[],
                    contains: &[
                        "model_id=scribe_v3_live",
                        "diarize=true",
                        "include_timestamps=true",
                    ],
                    not_contains: &["language_code="],
                },
                UrlTestCase {
                    name: "meta_model_uses_scribe_v3_live",
                    model: Some("cloud"),
                    languages: &[ISO639::En],
                    contains: &["model_id=scribe_v3_live", "diarize=true"],
                    not_contains: &["model_id=cloud"],
                },
                UrlTestCase {
                    name: "multi_lang_uses_first",
                    model: None,
                    languages: &[ISO639::Fr, ISO639::De],
                    contains: &["language_code=fr"],
                    not_contains: &["language_code=de"],
                },
            ],
        );
    }

    #[test]
    fn scribe_v3_live_parses_diarized_transcript_without_premature_commit() {
        let adapter = ElevenLabsAdapter::default();
        let _ = adapter.build_ws_url(
            API_BASE,
            &ListenParams {
                model: Some("scribe_v3_live".to_string()),
                ..Default::default()
            },
            1,
        );

        assert!(
            adapter
                .parse_response(
                    r#"{"message_type":"session_started","session_id":"s1","config":{"model_id":"scribe_v3_live","diarize":true}}"#
                )
                .is_empty()
        );

        let partial = adapter.parse_response(
            r#"{
                "message_type": "partial_transcript",
                "text": "Hello there",
                "words": [
                    {"text": "Hello", "start": 0.1, "end": 0.4, "type": "word", "speaker_id": "speaker_0"},
                    {"text": " ", "start": null, "end": null, "type": "spacing", "speaker_id": null},
                    {"text": "there", "start": null, "end": null, "type": "word", "speaker_id": null}
                ]
            }"#,
        );
        let StreamResponse::TranscriptResponse {
            is_final,
            start,
            duration,
            channel,
            metadata,
            ..
        } = &partial[0]
        else {
            panic!("expected partial transcript response");
        };
        assert!(!is_final);
        assert_eq!(
            metadata
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PROVISIONAL_PARTIALS_EXTRA_KEY))
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!((start - 0.1).abs() < f64::EPSILON);
        assert!((duration - 0.3).abs() < 1e-9);
        assert_eq!(channel.alternatives[0].transcript, "Hello there");
        assert_eq!(channel.alternatives[0].words.len(), 1);
        assert_eq!(channel.alternatives[0].words[0].word, "Hello");
        assert_eq!(channel.alternatives[0].words[0].speaker, Some(0));

        // Plain committed_transcript and un-diarized committed_transcript_with_timestamps
        // stay non-final while live diarization is active so the diarized follow-up is not dropped.
        let committed = adapter.parse_response(
            r#"{"message_type":"committed_transcript","segment_index":0,"text":"Hello there."}"#,
        );
        assert!(matches!(
            committed.as_slice(),
            [StreamResponse::TranscriptResponse {
                is_final: false,
                ..
            }]
        ));

        let committed_ts = adapter.parse_response(
            r#"{
                "message_type": "committed_transcript_with_timestamps",
                "segment_index": 0,
                "text": "Hello there.",
                "words": [
                    {"text": "Hello", "start": 0.1, "end": 0.4, "type": "word"},
                    {"text": "there.", "start": 0.5, "end": 0.9, "type": "word"}
                ]
            }"#,
        );
        let StreamResponse::TranscriptResponse {
            is_final: committed_ts_final,
            metadata: committed_ts_meta,
            ..
        } = &committed_ts[0]
        else {
            panic!("expected committed_transcript_with_timestamps response");
        };
        assert!(!committed_ts_final);
        assert_eq!(
            committed_ts_meta
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PENDING_COMMIT_EXTRA_KEY))
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!(
            committed_ts_meta
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PROVISIONAL_PARTIALS_EXTRA_KEY))
                .is_none()
        );
        assert_eq!(
            committed_ts_meta
                .extra
                .as_ref()
                .and_then(|extra| extra.get(SEGMENT_INDEX_EXTRA_KEY))
                .and_then(serde_json::Value::as_u64),
            Some(0)
        );

        let diarized = adapter.parse_response(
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
        );
        let StreamResponse::TranscriptResponse {
            is_final,
            speech_final,
            start,
            duration,
            channel,
            metadata,
            ..
        } = &diarized[0]
        else {
            panic!("expected diarized transcript response");
        };
        assert!(*is_final);
        assert!(*speech_final);
        assert!(
            metadata
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PROVISIONAL_PARTIALS_EXTRA_KEY))
                .is_none()
        );
        assert!(
            metadata
                .extra
                .as_ref()
                .and_then(|extra| extra.get(PENDING_COMMIT_EXTRA_KEY))
                .is_none()
        );
        assert_eq!(
            metadata
                .extra
                .as_ref()
                .and_then(|extra| extra.get(SEGMENT_INDEX_EXTRA_KEY))
                .and_then(serde_json::Value::as_u64),
            Some(0)
        );
        assert!((start - 0.1).abs() < f64::EPSILON);
        assert!((duration - 0.8).abs() < 1e-9);
        let alt = &channel.alternatives[0];
        assert_eq!(alt.transcript, "Hello there.");
        assert_eq!(alt.languages, vec!["en".to_string()]);
        assert_eq!(alt.words.len(), 2);
        assert_eq!(alt.words[0].speaker, Some(0));
        assert_eq!(alt.words[1].speaker, Some(1));

        assert!(
            adapter
                .parse_response(
                    r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_2","to_speaker_id":"speaker_1"}"#
                )
                .is_empty()
        );
        assert!(
            adapter
                .parse_response(
                    r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_1","to_speaker_id":"speaker_0"}"#
                )
                .is_empty()
        );
        // Cycles are ignored so speaker_0 stays canonical.
        assert!(
            adapter
                .parse_response(
                    r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_0","to_speaker_id":"speaker_2"}"#
                )
                .is_empty()
        );
        let merged_followup = adapter.parse_response(
            r#"{
                "message_type": "diarized_transcript",
                "segment_index": 1,
                "text": "Again.",
                "words": [
                    {"text": "Again.", "start": 1.0, "end": 1.4, "type": "word", "speaker_id": "speaker_2"}
                ]
            }"#,
        );
        let StreamResponse::TranscriptResponse { channel, .. } = &merged_followup[0] else {
            panic!("expected diarized follow-up");
        };
        assert_eq!(channel.alternatives[0].words[0].speaker, Some(0));

        // Forked sessions do not inherit speaker merge state from another channel.
        let forked = adapter.fork_session();
        let forked_diarized = forked.parse_response(
            r#"{
                "message_type": "diarized_transcript",
                "segment_index": 0,
                "text": "Separate.",
                "words": [
                    {"text": "Separate.", "start": 0.2, "end": 0.5, "type": "word", "speaker_id": "speaker_2"}
                ]
            }"#,
        );
        let StreamResponse::TranscriptResponse { channel, .. } = &forked_diarized[0] else {
            panic!("expected forked diarized transcript");
        };
        assert_eq!(channel.alternatives[0].words[0].speaker, Some(2));

        // scribe_v2_realtime keeps finalizing on committed_transcript_with_timestamps.
        let v2_adapter = ElevenLabsAdapter::default();
        let v2_committed = v2_adapter.parse_response(
            r#"{
                "message_type": "committed_transcript_with_timestamps",
                "text": "Hello",
                "words": [{"text": "Hello", "start": 0.1, "end": 0.4, "type": "word"}]
            }"#,
        );
        assert!(matches!(
            v2_committed.as_slice(),
            [StreamResponse::TranscriptResponse {
                is_final: true,
                speech_final: true,
                ..
            }]
        ));
    }
}
