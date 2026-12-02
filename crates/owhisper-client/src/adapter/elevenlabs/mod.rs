mod batch;
pub mod error;
mod language;
mod live;

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::adapter::parsing::parse_speaker_id;
use crate::providers::Provider;
use serde::Deserialize;

use super::LanguageSupport;

const MAX_SPEAKER_MERGES: usize = 256;
const MAX_PENDING_SEGMENTS: usize = 128;

#[derive(Debug, Clone)]
struct PendingSegmentEntry {
    provider_index: Option<u64>,
    span_ms: Option<(i64, i64)>,
    normalized_text: String,
}

#[derive(Debug, Default)]
struct PendingSegmentTracker {
    pending: VecDeque<PendingSegmentEntry>,
}

fn normalize_segment_text(text: &str) -> String {
    let mut out = String::new();
    let mut in_token = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if !in_token && !out.is_empty() {
                out.push(' ');
            }
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            in_token = true;
        } else {
            in_token = false;
        }
    }
    out
}

fn spans_overlap(a: (i64, i64), b: (i64, i64)) -> bool {
    a.0.max(b.0) < a.1.min(b.1)
}

#[derive(Clone, Default)]
pub struct ElevenLabsAdapter {
    diarize_enabled: Arc<AtomicBool>,
    speaker_merges: Arc<Mutex<HashMap<String, String>>>,
    pending_segments: Arc<Mutex<PendingSegmentTracker>>,
}

impl ElevenLabsAdapter {
    pub fn for_live_model(model: Option<&str>) -> Self {
        let resolved = Self::resolve_live_model(model);
        Self {
            diarize_enabled: Arc::new(AtomicBool::new(Self::supports_live_diarization(resolved))),
            speaker_merges: Arc::new(Mutex::new(HashMap::new())),
            pending_segments: Arc::new(Mutex::new(PendingSegmentTracker::default())),
        }
    }

    pub(super) fn diarize_enabled(&self) -> bool {
        self.diarize_enabled.load(Ordering::Relaxed)
    }

    pub(super) fn set_diarize_enabled(&self, enabled: bool) {
        self.diarize_enabled.store(enabled, Ordering::Relaxed);
    }

    pub(super) fn clear_session_state(&self) {
        self.speaker_merges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.pending_segments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .clear();
    }

    pub(super) fn track_pending_commit(
        &self,
        segment_index: Option<u64>,
        text: &str,
        span_ms: Option<(i64, i64)>,
    ) -> Option<u64> {
        let mut tracker = self
            .pending_segments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(idx) = segment_index {
            tracker
                .pending
                .retain(|entry| entry.provider_index != Some(idx));
        } else if let Some(incoming) = span_ms {
            tracker.pending.retain(|entry| {
                entry.provider_index.is_some()
                    || entry
                        .span_ms
                        .is_none_or(|pending| !spans_overlap(pending, incoming))
            });
        }
        if tracker.pending.len() >= MAX_PENDING_SEGMENTS {
            tracker.pending.pop_front();
        }
        tracker.pending.push_back(PendingSegmentEntry {
            provider_index: segment_index,
            span_ms,
            normalized_text: normalize_segment_text(text),
        });
        segment_index
    }

    pub(super) fn correlate_final_segment(
        &self,
        segment_index: Option<u64>,
        text: &str,
        span_ms: Option<(i64, i64)>,
    ) -> Option<u64> {
        let mut tracker = self
            .pending_segments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let retain_after_final = |pending: &mut VecDeque<PendingSegmentEntry>,
                                  resolved: Option<u64>| {
            pending.retain(|entry| match (resolved, entry.provider_index) {
                (Some(final_idx), Some(pending_idx)) => pending_idx > final_idx,
                _ => match (span_ms, entry.span_ms) {
                    (Some((_, final_end)), Some((pending_start, _))) => pending_start > final_end,
                    _ => false,
                },
            });
        };

        if let Some(idx) = segment_index {
            retain_after_final(&mut tracker.pending, Some(idx));
            return Some(idx);
        }

        if tracker.pending.is_empty() {
            return None;
        }

        let normalized = normalize_segment_text(text);
        let overlap_matches: Vec<usize> = match span_ms {
            Some(incoming) => tracker
                .pending
                .iter()
                .enumerate()
                .filter_map(|(pos, entry)| {
                    entry
                        .span_ms
                        .is_some_and(|pending| spans_overlap(pending, incoming))
                        .then_some(pos)
                })
                .collect(),
            None => Vec::new(),
        };

        let matched_pos = if overlap_matches.len() == 1 {
            Some(overlap_matches[0])
        } else if overlap_matches.len() > 1 && !normalized.is_empty() {
            let narrowed: Vec<usize> = overlap_matches
                .into_iter()
                .filter(|&pos| tracker.pending[pos].normalized_text == normalized)
                .collect();
            (narrowed.len() == 1).then(|| narrowed[0])
        } else if overlap_matches.is_empty() && !normalized.is_empty() {
            let text_matches: Vec<usize> = tracker
                .pending
                .iter()
                .enumerate()
                .filter_map(|(pos, entry)| (entry.normalized_text == normalized).then_some(pos))
                .collect();
            (text_matches.len() == 1).then(|| text_matches[0])
        } else {
            None
        };

        let resolved = matched_pos.and_then(|pos| tracker.pending[pos].provider_index);
        if resolved.is_none()
            && let Some(pos) = matched_pos
        {
            tracker.pending.remove(pos);
        }
        retain_after_final(&mut tracker.pending, resolved);
        resolved
    }

    pub(super) fn record_speaker_merge(&self, from_speaker_id: &str, to_speaker_id: &str) {
        let from = from_speaker_id.trim();
        let to = to_speaker_id.trim();
        if from.is_empty() || to.is_empty() || from == to {
            return;
        }

        let mut merges = self
            .speaker_merges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = merges.get(to).cloned().unwrap_or_else(|| to.to_string());
        if target == from {
            return;
        }
        if merges.len() >= MAX_SPEAKER_MERGES && !merges.contains_key(from) {
            return;
        }
        for existing_target in merges.values_mut() {
            if existing_target == from {
                *existing_target = target.clone();
            }
        }
        merges.insert(from.to_string(), target);
    }

    pub(super) fn resolve_speaker_id(&self, speaker_id: &str) -> Option<i32> {
        let trimmed = speaker_id.trim();
        if trimmed.is_empty() {
            return None;
        }

        let merges = self
            .speaker_merges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolved = merges.get(trimmed).map(String::as_str).unwrap_or(trimmed);
        parse_speaker_id(resolved).and_then(|id| i32::try_from(id).ok())
    }

    pub fn language_support_live(languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::min(languages.iter().map(language::single_language_support))
    }

    pub fn language_support_batch(languages: &[anlg_language::Language]) -> LanguageSupport {
        Self::language_support_live(languages)
    }

    pub fn is_supported_languages_live(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_live(languages).is_supported()
    }

    pub fn is_supported_languages_batch(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_batch(languages).is_supported()
    }

    pub(crate) fn build_ws_url_from_base(api_base: &str) -> (url::Url, Vec<(String, String)>) {
        super::build_ws_url_from_base_with(Provider::ElevenLabs, api_base, |parsed| {
            super::build_url_with_scheme(
                parsed,
                Provider::ElevenLabs.default_api_host(),
                Provider::ElevenLabs.ws_path(),
                true,
            )
        })
    }

    pub(crate) fn batch_api_url(api_base: &str) -> String {
        if api_base.is_empty() {
            return format!(
                "https://{}/v1/speech-to-text",
                Provider::ElevenLabs.default_api_host()
            );
        }

        let parsed: url::Url = api_base.parse().expect("invalid_api_base");
        super::build_url_with_scheme(
            &parsed,
            Provider::ElevenLabs.default_api_host(),
            "/v1/speech-to-text",
            false,
        )
        .to_string()
    }
}

pub(super) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
pub(crate) struct ElevenLabsWord {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub text: String,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    #[serde(default, rename = "type")]
    pub word_type: Option<String>,
    #[serde(default, alias = "speaker")]
    pub speaker_id: Option<String>,
}

pub(super) fn documented_language_codes() -> Vec<&'static str> {
    let mut codes = Vec::new();
    codes.extend_from_slice(language::EXCELLENT_LANGS);
    codes.extend_from_slice(language::HIGH_LANGS);
    codes.extend_from_slice(language::GOOD_LANGS);
    codes.extend_from_slice(language::MODERATE_LANGS);
    codes.extend_from_slice(language::NO_DATA_LANGS);
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_ws_url_from_base() {
        let cases = [
            (
                "",
                "wss://api.elevenlabs.io/v1/speech-to-text/realtime",
                vec![],
            ),
            (
                "https://api.elevenlabs.io",
                "wss://api.elevenlabs.io/v1/speech-to-text/realtime",
                vec![],
            ),
            (
                "https://api.anarlog.so?provider=elevenlabs",
                "wss://api.anarlog.so/listen",
                vec![("provider", "elevenlabs")],
            ),
            (
                "http://localhost:8787/listen?provider=elevenlabs",
                "ws://localhost:8787/listen",
                vec![("provider", "elevenlabs")],
            ),
        ];

        for (input, expected_url, expected_params) in cases {
            let (url, params) = ElevenLabsAdapter::build_ws_url_from_base(input);
            assert_eq!(url.as_str(), expected_url, "input: {}", input);
            assert_eq!(
                params,
                expected_params
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>(),
                "input: {}",
                input
            );
        }
    }

    #[test]
    fn test_is_host() {
        assert!(Provider::ElevenLabs.matches_url("https://api.elevenlabs.io"));
        assert!(Provider::ElevenLabs.matches_url("https://api.elevenlabs.io/v1"));
        assert!(!Provider::ElevenLabs.matches_url("https://api.deepgram.com"));
        assert!(!Provider::ElevenLabs.matches_url("https://api.assemblyai.com"));
    }

    #[test]
    fn test_batch_api_url() {
        for (input, expected) in [
            ("", "https://api.elevenlabs.io/v1/speech-to-text"),
            (
                "https://custom.elevenlabs.io",
                "https://custom.elevenlabs.io/v1/speech-to-text",
            ),
        ] {
            assert_eq!(
                ElevenLabsAdapter::batch_api_url(input),
                expected,
                "input: {input}"
            );
        }
    }
}
