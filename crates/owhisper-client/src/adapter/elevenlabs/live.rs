use anlg_ws_client::client::Message;
use owhisper_interface::ListenParams;
use owhisper_interface::stream::{Alternatives, Channel, Metadata, StreamResponse};
use serde::{Deserialize, Serialize};

use super::{ElevenLabsAdapter, ElevenLabsWord, deserialize_null_default};
use crate::adapter::RealtimeSttAdapter;
use crate::adapter::parsing::{WordBuilder, calculate_time_span, parse_speaker_id};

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
                vec![Self::build_response(&text, words, None, false, false, false)]
            }
            ElevenLabsMessage::CommittedTranscript { text, .. } => {
                if text.is_empty() {
                    return vec![];
                }
                let is_final = !self.diarize_enabled();
                vec![Self::build_response(
                    &text,
                    vec![],
                    None,
                    is_final,
                    is_final,
                    false,
                )]
            }
            ElevenLabsMessage::CommittedTranscriptWithTimestamps {
                text,
                words,
                language_code,
                ..
            } => {
                if text.is_empty() && words.is_empty() {
                    return vec![];
                }
                // When live diarization is active, ElevenLabs sends a separate
                // `diarized_transcript` right after commit with final speaker IDs.
                // Keep un-diarized timestamped commits non-final so the downstream
                // transcript processor does not advance its watermark and drop the
                // diarized follow-up.
                let has_speakers = words
                    .iter()
                    .any(|w| w.speaker_id.as_deref().and_then(parse_speaker_id).is_some());
                let is_final = !self.diarize_enabled() || has_speakers;
                vec![Self::build_response(
                    &text,
                    words,
                    language_code,
                    is_final,
                    is_final,
                    false,
                )]
            }
            ElevenLabsMessage::DiarizedTranscript {
                text,
                words,
                language_code,
                ..
            } => {
                if text.is_empty() && words.is_empty() {
                    return vec![];
                }
                vec![Self::build_response(
                    &text,
                    words,
                    language_code,
                    true,
                    true,
                    false,
                )]
            }
            ElevenLabsMessage::SpeakersMerged {
                from_speaker_id,
                to_speaker_id,
            } => {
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

    fn build_response(
        text: &str,
        words: Vec<ElevenLabsWord>,
        language_code: Option<String>,
        is_final: bool,
        speech_final: bool,
        from_finalize: bool,
    ) -> StreamResponse {
        let parsed_words: Vec<_> = words
            .iter()
            .filter(|w| {
                w.word_type.as_deref().is_none_or(|t| t == "word") && !w.text.trim().is_empty()
            })
            .map(|w| {
                let speaker = w
                    .speaker_id
                    .as_deref()
                    .and_then(parse_speaker_id)
                    .and_then(|id| i32::try_from(id).ok());
                WordBuilder::new(&w.text)
                    .start(w.start.unwrap_or(0.0))
                    .end(w.end.unwrap_or(0.0))
                    .confidence(1.0)
                    .speaker(speaker)
                    .language(language_code.clone())
                    .build()
            })
            .collect();

        let (start, duration) = calculate_time_span(&parsed_words);
        let transcript = if text.is_empty() {
            parsed_words
                .iter()
                .map(|w| w.word.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            text.to_string()
        };

        let channel = Channel {
            alternatives: vec![Alternatives {
                transcript,
                words: parsed_words,
                confidence: 1.0,
                languages: language_code.into_iter().collect(),
            }],
        };

        StreamResponse::TranscriptResponse {
            is_final,
            speech_final,
            from_finalize,
            start,
            duration,
            channel,
            metadata: Metadata::default(),
            channel_index: vec![0, 1],
        }
    }
}

#[cfg(test)]
mod tests {
    use anlg_language::ISO639;
    use owhisper_interface::ListenParams;
    use owhisper_interface::stream::StreamResponse;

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
                    contains: &["language_code=es"],
                    not_contains: &["diarize="],
                },
                UrlTestCase {
                    name: "empty_languages",
                    model: None,
                    languages: &[],
                    contains: &["model_id=", "include_timestamps=true"],
                    not_contains: &["language_code=", "diarize="],
                },
                UrlTestCase {
                    name: "multi_lang_uses_first",
                    model: None,
                    languages: &[ISO639::Fr, ISO639::De],
                    contains: &["language_code=fr"],
                    not_contains: &["language_code=de", "diarize="],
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
            is_final, channel, ..
        } = &partial[0]
        else {
            panic!("expected partial transcript response");
        };
        assert!(!is_final);
        assert_eq!(channel.alternatives[0].words.len(), 2);
        assert_eq!(channel.alternatives[0].words[0].speaker, Some(0));
        assert_eq!(channel.alternatives[0].words[1].speaker, None);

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
        assert!(matches!(
            committed_ts.as_slice(),
            [StreamResponse::TranscriptResponse {
                is_final: false,
                ..
            }]
        ));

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
            ..
        } = &diarized[0]
        else {
            panic!("expected diarized transcript response");
        };
        assert!(*is_final);
        assert!(*speech_final);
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
                    r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_2","to_speaker_id":"speaker_0"}"#
                )
                .is_empty()
        );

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
