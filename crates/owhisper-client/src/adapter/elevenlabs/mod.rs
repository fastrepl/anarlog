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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SegmentCorrelation {
    pub(super) segment_index: Option<u64>,
    pub(super) pending_commit_id: Option<u64>,
}

#[derive(Debug, Clone)]
struct PendingSegmentEntry {
    commit_id: u64,
    provider_index: Option<u64>,
    span_ms: Option<(i64, i64)>,
    normalized_text: String,
    survived_other_indexed_final: bool,
}

#[derive(Debug, Default)]
struct PendingSegmentTracker {
    next_commit_id: u64,
    pending: VecDeque<PendingSegmentEntry>,
}

impl PendingSegmentTracker {
    fn match_entry(
        &self,
        normalized: &str,
        span_ms: Option<(i64, i64)>,
        unindexed_only: bool,
    ) -> Option<usize> {
        let incoming = span_ms?;
        let mut total_overlaps = 0usize;
        let mut overlap_matches = Vec::new();
        let mut text_and_overlap = Vec::new();

        for (pos, entry) in self.pending.iter().enumerate() {
            if unindexed_only && entry.provider_index.is_some() {
                continue;
            }
            let Some(pending) = entry.span_ms else {
                continue;
            };
            if !spans_overlap(pending, incoming) {
                continue;
            }
            total_overlaps += 1;
            let text_match = !normalized.is_empty() && entry.normalized_text == normalized;
            let allow_overlap_fallback = if entry.survived_other_indexed_final {
                text_match
            } else if unindexed_only || entry.provider_index.is_some() {
                text_match
                    || normalized_words_overlap(&entry.normalized_text, normalized)
                    || spans_strongly_aligned(pending, incoming)
            } else {
                true
            };
            if text_match {
                text_and_overlap.push(pos);
            }
            if allow_overlap_fallback {
                overlap_matches.push(pos);
            }
        }

        if text_and_overlap.len() == 1 {
            Some(text_and_overlap[0])
        } else if text_and_overlap.is_empty() && total_overlaps == 1 && overlap_matches.len() == 1 {
            Some(overlap_matches[0])
        } else {
            None
        }
    }
}

fn normalized_words_overlap(a: &str, b: &str) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.split_whitespace()
            .any(|token| b.split_whitespace().any(|other| other == token))
}

fn spans_strongly_aligned(a: (i64, i64), b: (i64, i64)) -> bool {
    if a == b {
        return true;
    }
    let intersection = a.1.min(b.1).saturating_sub(a.0.max(b.0));
    let union = a.1.max(b.1).saturating_sub(a.0.min(b.0));
    intersection > 0 && union > 0 && i128::from(intersection) * 5 >= i128::from(union) * 4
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
    ) -> SegmentCorrelation {
        let mut tracker = self
            .pending_segments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let reused_commit_id = if let Some(idx) = segment_index {
            let mut existing_id = None;
            tracker.pending.retain(|entry| {
                if entry.provider_index == Some(idx) {
                    existing_id.get_or_insert(entry.commit_id);
                    false
                } else {
                    true
                }
            });
            existing_id
        } else if let Some(incoming) = span_ms {
            let mut existing_id = None;
            let mut removed = 0usize;
            tracker.pending.retain(|entry| {
                let overlaps = entry.provider_index.is_none()
                    && entry
                        .span_ms
                        .is_some_and(|pending| spans_overlap(pending, incoming));
                if overlaps {
                    existing_id.get_or_insert(entry.commit_id);
                    removed += 1;
                    false
                } else {
                    true
                }
            });
            (removed == 1).then_some(existing_id).flatten()
        } else {
            None
        };
        let commit_id = reused_commit_id.unwrap_or_else(|| {
            tracker.next_commit_id += 1;
            tracker.next_commit_id
        });
        if tracker.pending.len() >= MAX_PENDING_SEGMENTS {
            tracker.pending.pop_front();
        }
        tracker.pending.push_back(PendingSegmentEntry {
            commit_id,
            provider_index: segment_index,
            span_ms,
            normalized_text: normalize_segment_text(text),
            survived_other_indexed_final: false,
        });
        SegmentCorrelation {
            segment_index,
            pending_commit_id: Some(commit_id),
        }
    }

    pub(super) fn correlate_final_segment(
        &self,
        segment_index: Option<u64>,
        text: &str,
        span_ms: Option<(i64, i64)>,
    ) -> SegmentCorrelation {
        let mut tracker = self
            .pending_segments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let retain_after_final = |pending: &mut VecDeque<PendingSegmentEntry>,
                                  resolved_index: Option<u64>,
                                  matched_commit_id: Option<u64>| {
            let has_exact_match = matched_commit_id.is_some();
            pending.retain_mut(|entry| {
                if matched_commit_id == Some(entry.commit_id) {
                    return false;
                }
                let keep = match (resolved_index, entry.provider_index) {
                    (Some(final_idx), Some(pending_idx)) if pending_idx == final_idx => false,
                    (Some(final_idx), Some(pending_idx)) if pending_idx > final_idx => true,
                    _ if has_exact_match
                        || resolved_index.is_some()
                        || entry.provider_index.is_some() =>
                    {
                        match (span_ms, entry.span_ms) {
                            (Some((final_start, _)), Some((_, pending_end))) => {
                                pending_end > final_start
                            }
                            _ => false,
                        }
                    }
                    _ => match (span_ms, entry.span_ms) {
                        (Some((final_start, final_end)), Some((pending_start, pending_end))) => {
                            if pending_start >= final_end && pending_end > final_start {
                                true
                            } else if pending_end > final_end {
                                entry.span_ms = Some((pending_start.max(final_end), pending_end));
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    },
                };
                if keep && resolved_index.is_some() {
                    entry.survived_other_indexed_final = true;
                }
                keep
            });
        };

        let normalized = normalize_segment_text(text);
        if let Some(idx) = segment_index {
            let matched_pos = tracker
                .pending
                .iter()
                .position(|entry| entry.provider_index == Some(idx))
                .or_else(|| tracker.match_entry(&normalized, span_ms, true));
            let matched_commit_id = matched_pos.map(|pos| tracker.pending[pos].commit_id);
            retain_after_final(&mut tracker.pending, Some(idx), matched_commit_id);
            return SegmentCorrelation {
                segment_index: Some(idx),
                pending_commit_id: matched_commit_id,
            };
        }

        if tracker.pending.is_empty() {
            return SegmentCorrelation::default();
        }

        let matched_pos = tracker.match_entry(&normalized, span_ms, false);
        let resolved_index = matched_pos.and_then(|pos| tracker.pending[pos].provider_index);
        let matched_commit_id = matched_pos.map(|pos| tracker.pending[pos].commit_id);
        retain_after_final(&mut tracker.pending, resolved_index, matched_commit_id);
        SegmentCorrelation {
            segment_index: resolved_index,
            pending_commit_id: matched_commit_id,
        }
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
