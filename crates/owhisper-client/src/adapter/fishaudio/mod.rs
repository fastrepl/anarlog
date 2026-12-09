mod batch;

use super::{LanguageQuality, LanguageSupport};

pub(crate) const DEFAULT_MODEL: &str = "transcribe-2-pro";
const TRANSCRIBE_1_PRO: &str = "transcribe-1-pro";

#[derive(Clone, Default)]
pub struct FishAudioAdapter;

impl FishAudioAdapter {
    /// Both Pro models detect the spoken language, so any language set is
    /// accepted; a single configured language is sent as a hint.
    pub fn language_support_batch(_languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::Supported {
            quality: LanguageQuality::NoData,
        }
    }

    pub fn is_supported_languages_batch(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_batch(languages).is_supported()
    }

    /// Fish bills any `model` header that is not an exact Pro model id as the
    /// deprecated `transcribe-1`, so everything else resolves to the default.
    pub(crate) fn resolve_model(model: Option<&str>) -> &'static str {
        match model {
            Some(TRANSCRIBE_1_PRO) => TRANSCRIBE_1_PRO,
            _ => DEFAULT_MODEL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_model_keeps_pro_models_and_defaults_everything_else() {
        assert_eq!(
            FishAudioAdapter::resolve_model(Some("transcribe-1-pro")),
            "transcribe-1-pro"
        );
        for model in [
            None,
            Some(""),
            Some("cloud"),
            Some("transcribe-1"),
            Some("Transcribe-2-Pro"),
            Some("transcribe-2-pro"),
        ] {
            assert_eq!(FishAudioAdapter::resolve_model(model), "transcribe-2-pro");
        }
    }
}
