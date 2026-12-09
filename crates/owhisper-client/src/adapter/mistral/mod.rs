mod batch;
mod live;

use crate::providers::Provider;

use super::{LanguageQuality, LanguageSupport};

const SUPPORTED_LANGUAGES: &[&str] = &[
    "en", "zh", "hi", "es", "ar", "fr", "pt", "ru", "de", "ja", "ko", "it", "nl",
];

pub(crate) const VOXTRAL_3_BATCH_MODEL: &str = "voxtral-mini-transcribe-3-0";
pub(crate) const VOXTRAL_3_REALTIME_MODEL: &str = "voxtral-mini-transcribe-realtime-3-0";
const VOXTRAL_2_BATCH_MODEL: &str = "voxtral-mini-2602";
const VOXTRAL_2_REALTIME_MODEL: &str = "voxtral-mini-transcribe-realtime-2602";

// https://docs.mistral.ai/studio/audio/specs-and-limits/languages lists these 53 for Voxtral 3
// file transcription. The realtime model's 45 aren't listed, so it keeps the Voxtral 2 list.
const VOXTRAL_3_BATCH_LANGUAGES: &[&str] = &[
    "ar", "bn", "bg", "my", "ca", "zh", "cs", "da", "nl", "en", "et", "tl", "fi", "fr", "de", "el",
    "gu", "hi", "hu", "is", "id", "it", "ja", "kn", "km", "ko", "lv", "lt", "lb", "mk", "ms", "ml",
    "mt", "mr", "no", "or", "fa", "pl", "pt", "pa", "ro", "ru", "sr", "sk", "sl", "es", "sv", "ta",
    "te", "th", "tr", "uk", "vi",
];

fn is_voxtral_3_batch_model(model: &str) -> bool {
    matches!(
        model,
        "voxtral-mini-transcribe-3-0"
            | "voxtral-small-transcribe-3-0"
            | "voxtral-mini-transcribe-3"
            | "voxtral-small-transcribe-3"
            | "voxtral-mini-transcribe-latest"
            | "voxtral-small-transcribe-latest"
    )
}

#[derive(Clone)]
pub struct MistralAdapter {
    word_counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Default for MistralAdapter {
    fn default() -> Self {
        Self {
            word_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
}

impl MistralAdapter {
    /// Voxtral 3's file models, which have no realtime model of their own.
    pub fn is_voxtral_3_file_model(model: &str) -> bool {
        is_voxtral_3_batch_model(model)
    }

    fn language_support_impl(
        languages: &[anlg_language::Language],
        supported: &[&str],
    ) -> LanguageSupport {
        if languages.is_empty() {
            return LanguageSupport::Supported {
                quality: LanguageQuality::NoData,
            };
        }

        // Voxtral documents ISO-639-1 codes only. OS locales like de-DE must
        // still match; matches_any_code does not fall back across alpha regions.
        if languages
            .iter()
            .all(|lang| supported.contains(&lang.iso639().code()))
        {
            LanguageSupport::Supported {
                quality: LanguageQuality::NoData,
            }
        } else {
            LanguageSupport::NotSupported
        }
    }

    pub fn language_support_live(languages: &[anlg_language::Language]) -> LanguageSupport {
        Self::language_support_impl(languages, SUPPORTED_LANGUAGES)
    }

    pub fn language_support_batch(
        languages: &[anlg_language::Language],
        model: Option<&str>,
    ) -> LanguageSupport {
        let supported = if is_voxtral_3_batch_model(batch::resolve_batch_model(model)) {
            VOXTRAL_3_BATCH_LANGUAGES
        } else {
            SUPPORTED_LANGUAGES
        };
        Self::language_support_impl(languages, supported)
    }

    pub fn is_supported_languages_live(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_live(languages).is_supported()
    }

    pub fn is_supported_languages_batch(
        languages: &[anlg_language::Language],
        model: Option<&str>,
    ) -> bool {
        Self::language_support_batch(languages, model).is_supported()
    }

    pub(crate) fn build_ws_url_from_base(api_base: &str) -> (url::Url, Vec<(String, String)>) {
        super::build_ws_url_from_base_with(Provider::Mistral, api_base, |parsed| {
            super::build_url_with_scheme(
                parsed,
                Provider::Mistral.default_ws_host(),
                Provider::Mistral.ws_path(),
                true,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_ws_url_from_base() {
        for (input, expected_url, expected_params) in [
            (
                "",
                "wss://api.mistral.ai/v1/audio/transcriptions/realtime",
                vec![],
            ),
            (
                "https://api.anarlog.so?provider=mistral",
                "wss://api.anarlog.so/listen",
                vec![("provider", "mistral")],
            ),
        ] {
            let (url, params) = MistralAdapter::build_ws_url_from_base(input);
            assert_eq!(url.as_str(), expected_url, "input: {input}");
            assert_eq!(
                params,
                expected_params
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>(),
                "input: {input}"
            );
        }
    }

    #[test]
    fn test_is_mistral_host() {
        assert!(Provider::Mistral.is_host("api.mistral.ai"));
        assert!(Provider::Mistral.is_host("mistral.ai"));
        assert!(!Provider::Mistral.is_host("api.openai.com"));
    }

    #[test]
    fn regional_locales_match_documented_iso639_codes() {
        let de_de: anlg_language::Language = "de-DE".parse().unwrap();
        let en_us: anlg_language::Language = "en-US".parse().unwrap();
        let ja_jp: anlg_language::Language = "ja-JP".parse().unwrap();
        let pl: anlg_language::Language = "pl".parse().unwrap();

        assert!(MistralAdapter::is_supported_languages_batch(
            &[de_de],
            Some(VOXTRAL_2_BATCH_MODEL)
        ));
        assert!(MistralAdapter::is_supported_languages_live(&[en_us, ja_jp]));
        assert!(!MistralAdapter::is_supported_languages_batch(
            std::slice::from_ref(&pl),
            Some(VOXTRAL_2_BATCH_MODEL)
        ));
        assert!(!MistralAdapter::is_supported_languages_live(
            std::slice::from_ref(&pl)
        ));
        for model in [
            VOXTRAL_3_BATCH_MODEL,
            "voxtral-small-transcribe-3-0",
            "voxtral-small-transcribe-3",
        ] {
            assert!(MistralAdapter::is_supported_languages_batch(
                std::slice::from_ref(&pl),
                Some(model)
            ));
        }
    }
}
