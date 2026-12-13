use crate::adapter::{LanguageQuality, LanguageSupport};

// https://www.assemblyai.com/docs/streaming/select-the-speech-model
// https://www.assemblyai.com/docs/streaming/multilingual-transcription
// universal-3-5-pro (a saved, deprecated live choice) supports 18 streaming languages.
pub(super) const STREAMING_LANGUAGES_U35: &[&str] = &[
    "en", "es", "de", "fr", "pt", "it", "tr", "nl", "sv", "no", "da", "fi", "hi", "vi", "ar", "he",
    "ja", "zh",
];

// universal-3-6-pro and assemblyai-stt-3-7-realtime (the default live speech_model) expand
// streaming coverage to 32 languages (including ISO 639-3 "yue").
pub(super) const STREAMING_LANGUAGES_U36: &[&str] = &[
    "af", "ar", "ca", "da", "de", "en", "es", "et", "fa", "fi", "fr", "gl", "he", "hi", "it", "ja",
    "ko", "mr", "nl", "nn", "no", "pt", "ro", "ru", "sv", "tr", "ur", "vi", "xh", "yue", "zh",
    "zu",
];

pub(super) fn streaming_languages(model: Option<&str>) -> &'static [&'static str] {
    match super::AssemblyAIAdapter::live_speech_model(model) {
        "universal-3-6-pro" | "assemblyai-stt-3-7-realtime" => STREAMING_LANGUAGES_U36,
        _ => STREAMING_LANGUAGES_U35,
    }
}

// https://www.assemblyai.com/docs/pre-recorded-audio/supported-languages
pub(super) const BATCH_LANGUAGES: &[&str] = &[
    // High
    "en", "es", "fr", "de", "id", "it", "ja", "nl", "pl", "pt", "ru", "tr", "uk", "ca",
    // Good
    "ar", "az", "bg", "bs", "zh", "cs", "da", "el", "et", "fi", "gl", "hi", "hr", "hu", "ko", "mk",
    "ms", "no", "ro", "sk", "sv", "th", "ur", "vi", // Moderate
    "af", "be", "cy", "fa", "he", "hy", "is", "kk", "lt", "lv", "mi", "mr", "sl", "sw", "ta",
    // Fair
    "am", "bn", "gu", "ka", "km", "kn", "lo", "ml", "mn", "mt", "my", "ne", "pa", "ps", "so", "sr",
    "te", "uz",
];

pub(super) fn single_language_support_live(
    language: &anlg_language::Language,
    supported: &[&str],
) -> LanguageSupport {
    if supported.contains(&language.iso639().code()) {
        LanguageSupport::Supported {
            quality: LanguageQuality::High,
        }
    } else {
        LanguageSupport::NotSupported
    }
}

// AssemblyAI-STT-3.7 also hears these, which the rest of the recorded stack does not.
const STT_3_7_ONLY_BATCH_LANGUAGES: &[&str] = &["nn", "xh", "yue", "zu"];

pub(super) fn single_language_support_batch(
    language: &anlg_language::Language,
    model: Option<&str>,
) -> LanguageSupport {
    let code = language.iso639().code();
    let stt_3_7 = super::AssemblyAIAdapter::resolve_batch_speech_models(model)
        .iter()
        .any(|model| model == "assemblyai-stt-3-7");
    if BATCH_LANGUAGES.contains(&code) || (stt_3_7 && STT_3_7_ONLY_BATCH_LANGUAGES.contains(&code))
    {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    } else {
        LanguageSupport::NotSupported
    }
}
