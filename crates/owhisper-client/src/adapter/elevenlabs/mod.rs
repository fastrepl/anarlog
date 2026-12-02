mod batch;
pub mod error;
mod language;
mod live;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::providers::Provider;
use serde::Deserialize;

use super::LanguageSupport;

#[derive(Clone, Default)]
pub struct ElevenLabsAdapter {
    diarize_enabled: Arc<AtomicBool>,
}

impl ElevenLabsAdapter {
    pub fn for_live_model(model: Option<&str>) -> Self {
        let resolved = Self::resolve_live_model(model);
        Self {
            diarize_enabled: Arc::new(AtomicBool::new(Self::supports_live_diarization(resolved))),
        }
    }

    pub(super) fn diarize_enabled(&self) -> bool {
        self.diarize_enabled.load(Ordering::Relaxed)
    }

    pub(super) fn set_diarize_enabled(&self, enabled: bool) {
        self.diarize_enabled.store(enabled, Ordering::Relaxed);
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
