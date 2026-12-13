use anlg_ws_client::client::Message;
use owhisper_interface::ListenParams;
use owhisper_interface::stream::{Alternatives, Channel, Metadata, StreamResponse};
use serde::Deserialize;

use super::AssemblyAIAdapter;
use crate::adapter::RealtimeSttAdapter;
use crate::adapter::parsing::{WordBuilder, calculate_time_span, ms_to_secs};

// https://www.assemblyai.com/docs/api-reference/streaming-api/streaming-api.md
impl RealtimeSttAdapter for AssemblyAIAdapter {
    fn provider_name(&self) -> &'static str {
        "assemblyai"
    }

    fn is_supported_languages(
        &self,
        languages: &[anlg_language::Language],
        model: Option<&str>,
    ) -> bool {
        languages.is_empty() || Self::language_support_live(languages, model).is_supported()
    }

    fn supports_native_multichannel(&self) -> bool {
        // https://www.assemblyai.com/docs/universal-streaming/multichannel-streams.md
        false
    }

    fn build_ws_url(&self, api_base: &str, params: &ListenParams, _channels: u8) -> url::Url {
        let (mut url, existing_params) = Self::streaming_ws_url(api_base);

        {
            let mut query_pairs = url.query_pairs_mut();

            for (key, value) in &existing_params {
                query_pairs.append_pair(key, value);
            }

            let sample_rate = params.sample_rate.to_string();
            query_pairs.append_pair("sample_rate", &sample_rate);
            query_pairs.append_pair("encoding", "pcm_s16le");
            query_pairs.append_pair(
                "speech_model",
                Self::live_speech_model(params.model.as_deref()),
            );
            if params.languages.len() > 1 {
                query_pairs.append_pair("language_detection", "true");
            }

            if let Some(custom) = &params.custom_query
                && let Some(max_silence) = custom.get("max_turn_silence")
            {
                query_pairs.append_pair("max_turn_silence", max_silence);
            }

            // Diarization is always on, as with every other live provider and the
            // AssemblyAI batch path; participant hints only bound the speaker count.
            query_pairs.append_pair("speaker_labels", "true");
            if let Some(max_speakers) = Self::streaming_max_speakers(params) {
                query_pairs.append_pair("max_speakers", &max_speakers.to_string());
            }

            if !params.keywords.is_empty() {
                let keyterms_json = serde_json::to_string(&params.keywords).unwrap_or_default();
                query_pairs.append_pair("keyterms_prompt", &keyterms_json);
            }
        }

        url
    }

    fn build_auth_header(&self, api_key: Option<&str>) -> Option<(&'static str, String)> {
        api_key.and_then(|k| crate::providers::Provider::AssemblyAI.build_auth_header(k))
    }

    fn keep_alive_message(&self) -> Option<Message> {
        None
    }

    fn finalize_message(&self) -> Message {
        Message::Text(r#"{"type":"Terminate"}"#.into())
    }

    fn parse_response(&self, raw: &str) -> Vec<StreamResponse> {
        let msg: AssemblyAIMessage = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(_e) => {
                tracing::warn!(
                    error.type = "invalid_provider_payload",
                    anarlog.payload.size_bytes = raw.len() as u64,
                    "assemblyai_json_parse_failed"
                );
                return vec![];
            }
        };

        match msg {
            AssemblyAIMessage::Begin { id: _, expires_at } => {
                tracing::debug!(
                    anarlog.stt.provider_session.expires_at = %expires_at,
                    "assemblyai_session_began"
                );
                vec![]
            }
            AssemblyAIMessage::Turn(turn) => Self::parse_turn(turn),
            AssemblyAIMessage::Termination {
                audio_duration_seconds,
                session_duration_seconds,
            } => {
                tracing::debug!(
                    anarlog.audio.duration_s = audio_duration_seconds,
                    anarlog.stt.provider_session.duration_s = session_duration_seconds,
                    "assemblyai_session_terminated"
                );
                vec![StreamResponse::TerminalResponse {
                    request_id: String::new(),
                    created: String::new(),
                    duration: audio_duration_seconds as f64,
                    channels: 1,
                }]
            }
            AssemblyAIMessage::Error { error } => {
                crate::log_provider_failure("assemblyai", "provider_error", None, &error);
                vec![StreamResponse::ErrorResponse {
                    error_code: None,
                    error_message: error,
                    provider: "assemblyai".to_string(),
                }]
            }
            AssemblyAIMessage::Unknown => {
                tracing::debug!(
                    anarlog.payload.size_bytes = raw.len() as u64,
                    "assemblyai_unknown_message"
                );
                vec![]
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum AssemblyAIMessage {
    Begin {
        id: String,
        expires_at: u64,
    },
    Turn(TurnMessage),
    Termination {
        audio_duration_seconds: u64,
        session_duration_seconds: u64,
    },
    Error {
        error: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct TurnMessage {
    #[serde(default)]
    #[allow(dead_code)]
    turn_order: u32,
    #[serde(default)]
    turn_is_formatted: bool,
    #[serde(default)]
    end_of_turn: bool,
    #[serde(default)]
    transcript: String,
    #[serde(default)]
    speaker_label: Option<String>,
    #[serde(default)]
    utterance: Option<String>,
    #[serde(default)]
    language_code: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    language_confidence: Option<f64>,
    #[serde(default)]
    end_of_turn_confidence: f64,
    #[serde(default)]
    words: Vec<AssemblyAIWord>,
}

#[derive(Debug, Deserialize)]
struct AssemblyAIWord {
    text: String,
    #[serde(default)]
    start: u64,
    #[serde(default)]
    end: u64,
    #[serde(default)]
    confidence: f64,
    #[serde(default)]
    #[allow(dead_code)]
    word_is_final: bool,
}

// Default streaming model, AssemblyAI's notetaker model. Universal-3.5 Pro is deprecated
// (retiring 2027-02-01) and only a saved 3.5 Pro choice still asks for it; retired u3-rt-pro /
// universal-3-pro selections and the removed whisper-rt fallback land on the default.
const LIVE_SPEECH_MODEL: &str = "assemblyai-stt-3-7-realtime";

impl AssemblyAIAdapter {
    pub(super) fn live_speech_model(model: Option<&str>) -> &'static str {
        match model {
            Some("universal-3-6-pro-realtime" | "universal-3-6-pro") => "universal-3-6-pro",
            Some("universal-3-5-pro-realtime" | "universal-3-5-pro") => "universal-3-5-pro",
            _ => LIVE_SPEECH_MODEL,
        }
    }

    fn streaming_max_speakers(params: &ListenParams) -> Option<u32> {
        params.max_speakers.or(params.num_speakers).or_else(|| {
            params
                .custom_query
                .as_ref()
                .and_then(|custom| custom.get("max_speakers"))
                .and_then(|value| value.parse().ok())
        })
    }

    fn parse_speaker_label(label: Option<&str>) -> Option<i32> {
        let label = label?.trim();
        if label.is_empty() || label.eq_ignore_ascii_case("unknown") {
            return None;
        }

        let upper = label.as_bytes().first().copied()?.to_ascii_uppercase();
        if !upper.is_ascii_uppercase() {
            return None;
        }

        Some((upper - b'A') as i32)
    }

    fn parse_turn(turn: TurnMessage) -> Vec<StreamResponse> {
        tracing::debug!(
            transcript_chars = turn.transcript.chars().count(),
            utterance_chars = turn.utterance.as_deref().map(str::len).unwrap_or_default(),
            words_len = turn.words.len(),
            turn_is_formatted = turn.turn_is_formatted,
            end_of_turn = turn.end_of_turn,
            "assemblyai_turn_received"
        );

        if turn.transcript.is_empty() && turn.words.is_empty() {
            return vec![];
        }

        let is_final = turn.turn_is_formatted || turn.end_of_turn;
        let speech_final = turn.end_of_turn;
        let from_finalize = false;
        let speaker = Self::parse_speaker_label(turn.speaker_label.as_deref());

        let words: Vec<_> = turn
            .words
            .iter()
            .filter(|w| w.word_is_final)
            .map(|w| {
                WordBuilder::new(&w.text)
                    .start(ms_to_secs(w.start))
                    .end(ms_to_secs(w.end))
                    .confidence(w.confidence)
                    .speaker(speaker)
                    .language(turn.language_code.clone())
                    .build()
            })
            .collect();

        let (start, duration) = calculate_time_span(&words);

        let transcript = if turn.turn_is_formatted {
            turn.transcript.clone()
        } else if let Some(ref utt) = turn.utterance {
            if !utt.is_empty() {
                utt.clone()
            } else if !turn.transcript.is_empty() {
                turn.transcript.clone()
            } else {
                words
                    .iter()
                    .map(|w| w.word.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        } else if !turn.transcript.is_empty() {
            turn.transcript.clone()
        } else {
            words
                .iter()
                .map(|w| w.word.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };

        let channel = Channel {
            alternatives: vec![Alternatives {
                transcript,
                words,
                confidence: turn.end_of_turn_confidence,
                languages: turn.language_code.map(|l| vec![l]).unwrap_or_default(),
            }],
        };

        vec![StreamResponse::TranscriptResponse {
            is_final,
            speech_final,
            from_finalize,
            start,
            duration,
            channel,
            metadata: Metadata::default(),
            channel_index: vec![0, 1],
        }]
    }
}

#[cfg(test)]
mod tests {
    use anlg_language::ISO639;
    use owhisper_interface::stream::StreamResponse;

    use super::{AssemblyAIAdapter, AssemblyAIWord, TurnMessage};
    use crate::adapter::RealtimeSttAdapter;
    use crate::test_utils::{UrlTestCase, run_url_test_cases};

    const API_BASE: &str = "https://api.assemblyai.com";

    #[test]
    fn live_language_urls() {
        run_url_test_cases(
            &AssemblyAIAdapter::default(),
            API_BASE,
            &[
                UrlTestCase {
                    name: "english_only",
                    model: None,
                    languages: &[ISO639::En],
                    contains: &["speech_model=assemblyai-stt-3-7-realtime"],
                    not_contains: &["format_turns", "language=", "language_detection"],
                },
                UrlTestCase {
                    name: "empty_defaults_to_english",
                    model: None,
                    languages: &[],
                    contains: &["speech_model=assemblyai-stt-3-7-realtime"],
                    not_contains: &["format_turns", "language=", "language_detection"],
                },
                UrlTestCase {
                    name: "meta_model_uses_default",
                    model: Some("cloud"),
                    languages: &[ISO639::Ko],
                    contains: &["speech_model=assemblyai-stt-3-7-realtime"],
                    not_contains: &["speech_model=universal-3-5-pro", "speech_model=cloud"],
                },
                UrlTestCase {
                    name: "explicit_supported_language_keeps_u35",
                    model: Some("universal-3-5-pro-realtime"),
                    languages: &[ISO639::Es],
                    contains: &["speech_model=universal-3-5-pro"],
                    not_contains: &["format_turns", "language=", "speech_model=whisper-rt"],
                },
                UrlTestCase {
                    name: "explicit_stt_3_7_realtime_routes_to_stt_3_7_realtime",
                    model: Some("assemblyai-stt-3-7-realtime"),
                    languages: &[ISO639::En],
                    contains: &[
                        "speech_model=assemblyai-stt-3-7-realtime",
                        "speaker_labels=true",
                    ],
                    not_contains: &["format_turns", "speech_model=universal-3-5-pro"],
                },
                UrlTestCase {
                    name: "explicit_stt_3_7_batch_routes_to_stt_3_7_realtime",
                    model: Some("assemblyai-stt-3-7"),
                    languages: &[ISO639::Ko],
                    contains: &[
                        "speech_model=assemblyai-stt-3-7-realtime",
                        "speaker_labels=true",
                    ],
                    not_contains: &["format_turns", "speech_model=universal-3-5-pro"],
                },
                UrlTestCase {
                    name: "explicit_u36_model_routes_to_u36",
                    model: Some("universal-3-6-pro-realtime"),
                    languages: &[ISO639::En],
                    contains: &["speech_model=universal-3-6-pro"],
                    not_contains: &["format_turns", "speech_model=universal-3-5-pro"],
                },
                UrlTestCase {
                    name: "retired_u3_model_routes_to_default",
                    model: Some("u3-rt-pro"),
                    languages: &[ISO639::Es],
                    contains: &["speech_model=assemblyai-stt-3-7-realtime"],
                    not_contains: &[
                        "format_turns",
                        "language=",
                        "speech_model=whisper-rt",
                        "speech_model=u3-rt-pro",
                    ],
                },
                UrlTestCase {
                    name: "supported_multi_language_uses_default",
                    model: None,
                    languages: &[ISO639::En, ISO639::Es],
                    contains: &[
                        "speech_model=assemblyai-stt-3-7-realtime",
                        "language_detection=true",
                    ],
                    not_contains: &["format_turns", "language=", "speech_model=whisper-rt"],
                },
                UrlTestCase {
                    name: "u35_language_outside_legacy_u3_keeps_u35",
                    model: Some("universal-3-5-pro-realtime"),
                    languages: &[ISO639::Ja],
                    contains: &["speech_model=universal-3-5-pro"],
                    not_contains: &["format_turns", "language=", "speech_model=whisper-rt"],
                },
                UrlTestCase {
                    name: "removed_whisper_rt_selection_routes_to_default",
                    model: Some("whisper-rt"),
                    languages: &[ISO639::En],
                    contains: &["speech_model=assemblyai-stt-3-7-realtime"],
                    not_contains: &["format_turns", "speech_model=whisper-rt"],
                },
            ],
        );
    }

    #[test]
    fn live_diarization_query_params_follow_speaker_hints() {
        for (params, expected_max) in [
            (
                owhisper_interface::ListenParams {
                    model: Some("universal-3-5-pro-realtime".to_string()),
                    num_speakers: Some(3),
                    ..Default::default()
                },
                Some("max_speakers=3"),
            ),
            (
                owhisper_interface::ListenParams {
                    model: Some("universal-3-5-pro-realtime".to_string()),
                    min_speakers: Some(2),
                    ..Default::default()
                },
                None,
            ),
            // An ad-hoc meeting has no participant list; remote speakers must
            // still be told apart, just without a cap.
            (
                owhisper_interface::ListenParams {
                    model: Some("universal-3-5-pro-realtime".to_string()),
                    ..Default::default()
                },
                None,
            ),
        ] {
            let url = AssemblyAIAdapter.build_ws_url(API_BASE, &params, 1);

            let query = url.query().expect("query string");
            assert!(query.contains("speaker_labels=true"));
            match expected_max {
                Some(expected) => assert!(query.contains(expected)),
                None => assert!(!query.contains("max_speakers")),
            }
        }
    }

    #[test]
    fn test_language_support_live_tracks_selected_streaming_model() {
        assert!(AssemblyAIAdapter::language_support_live(&[], None).is_supported());
        assert!(
            AssemblyAIAdapter::language_support_live(&[ISO639::Ja.into()], None).is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_live(&[ISO639::En.into(), ISO639::Es.into()], None)
                .is_supported()
        );

        // Korean is not supported by universal-3-5-pro streaming, but is supported by the
        // default assemblyai-stt-3-7-realtime and universal-3-6-pro-realtime (32 streaming
        // languages) and batch Universal-2.
        assert!(
            AssemblyAIAdapter::language_support_live(&[ISO639::Ko.into()], None).is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_live(&[ISO639::En.into(), ISO639::Ko.into()], None)
                .is_supported()
        );
        assert!(
            !AssemblyAIAdapter::language_support_live(
                &[ISO639::Ko.into()],
                Some("universal-3-5-pro-realtime")
            )
            .is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_live(
                &[ISO639::Ko.into()],
                Some("universal-3-6-pro-realtime")
            )
            .is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_live(
                &[ISO639::En.into(), ISO639::Ko.into()],
                Some("universal-3-6-pro-realtime")
            )
            .is_supported()
        );
        // Thai is still batch-only (not in universal-3-6-pro / assemblyai-stt-3-7-realtime's 32 streaming languages).
        assert!(
            AssemblyAIAdapter::language_support_live(
                &[ISO639::Ko.into()],
                Some("assemblyai-stt-3-7-realtime")
            )
            .is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_live(
                &[ISO639::En.into(), ISO639::Ko.into()],
                Some("assemblyai-stt-3-7-realtime")
            )
            .is_supported()
        );
        assert!(
            !AssemblyAIAdapter::language_support_live(
                &[ISO639::Th.into()],
                Some("assemblyai-stt-3-7-realtime")
            )
            .is_supported()
        );
        assert!(
            !AssemblyAIAdapter::language_support_live(
                &[ISO639::Th.into()],
                Some("universal-3-6-pro-realtime")
            )
            .is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_batch(&[ISO639::Th.into()], None).is_supported()
        );
        assert!(
            AssemblyAIAdapter::language_support_batch(&[ISO639::Ko.into()], None).is_supported()
        );
    }

    #[test]
    fn parse_turn_maps_speaker_labels_to_word_speakers() {
        let responses = AssemblyAIAdapter::parse_turn(TurnMessage {
            turn_order: 1,
            turn_is_formatted: true,
            end_of_turn: true,
            transcript: "Hello there".to_string(),
            speaker_label: Some("B".to_string()),
            utterance: None,
            language_code: Some("en".to_string()),
            language_confidence: None,
            end_of_turn_confidence: 0.99,
            words: vec![AssemblyAIWord {
                text: "Hello".to_string(),
                start: 0,
                end: 500,
                confidence: 0.9,
                word_is_final: true,
            }],
        });

        let StreamResponse::TranscriptResponse { channel, .. } = &responses[0] else {
            panic!("expected transcript response");
        };

        assert_eq!(channel.alternatives[0].words[0].speaker, Some(1));
    }
}
