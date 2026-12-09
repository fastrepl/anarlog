use std::str::FromStr;

use owhisper_client::{
    AdapterKind, DashScopeStreamingAdapter, DeepgramModel, GladiaAdapter, Provider, SonioxModel,
    is_meta_model,
};
use owhisper_interface::ListenParams;

fn provider_supports_model(
    provider: Provider,
    model: &str,
    languages: &[anlg_language::Language],
    for_batch: bool,
) -> bool {
    match provider {
        Provider::Deepgram => DeepgramModel::from_str(model).is_ok_and(|parsed_model| {
            (!for_batch || !parsed_model.is_flux())
                && languages
                    .iter()
                    .all(|lang| parsed_model.supports_language(lang))
        }),
        Provider::Soniox => SonioxModel::from_str(model).is_ok(),
        Provider::AssemblyAI => matches!(
            model,
            "assemblyai-stt-3-7"
                | "assemblyai-stt-3-7-realtime"
                | "universal-3-5-pro"
                | "universal-3-5-pro-realtime"
                | "universal-3-6-pro-realtime"
                | "universal-3-pro"
                | "u3-rt-pro"
                | "universal-2"
                | "universal"
                | "slam-1"
                | "nano"
                | "best"
        ),
        Provider::Gladia => {
            model == provider.default_live_model()
                || model == provider.default_batch_model()
                || (for_batch
                    && model == "solaria-3"
                    && GladiaAdapter::is_supported_languages_batch(languages, Some("solaria-3")))
        }
        Provider::ElevenLabs => matches!(
            model,
            "scribe_v3_live" | "scribe_v3" | "scribe_v2_realtime" | "scribe_v2" | "scribe_v1"
        ),
        Provider::OpenAI => matches!(
            model,
            "gpt-live-transcribe"
                | "gpt-transcribe"
                | "gpt-4o-transcribe"
                | "gpt-4o-mini-transcribe"
                | "gpt-4o-mini-transcribe-2025-12-15"
                | "gpt-4o-transcribe-diarize"
                | "whisper-1"
        ),
        Provider::Mistral => model.starts_with("voxtral-"),
        Provider::DashScope => {
            model == provider.default_live_model()
                || model == provider.default_batch_model()
                || DashScopeStreamingAdapter::is_model(model)
                || model.starts_with("qwen")
        }
        Provider::Cartesia => matches!(model, "ink-2" | "ink-whisper"),
        Provider::Fireworks => matches!(model, "whisper-v3-turbo" | "whisper-v3"),
        Provider::AquaVoice => matches!(model, "avalon-v1.5" | "avalon-v1-en"),
        Provider::Pyannote => matches!(
            model,
            "parakeet-tdt-0.6b-v3" | "faster-whisper-large-v3-turbo"
        ),
        Provider::Cohere => matches!(
            model,
            "cohere-transcribe-2.0"
                | "cohere-transcribe-2.0-nano"
                | "cohere-transcribe-03-2026"
                | "cohere-transcribe-arabic-07-2026"
        ),
        _ => model == provider.default_live_model() || model == provider.default_batch_model(),
    }
}

/// The requested live model as telemetry may record it: an exact model ID this provider supports,
/// never an open-ended client value.
pub(super) fn telemetry_model(provider: Provider, model: Option<&str>) -> &str {
    let Some(model) = model else {
        return "default";
    };
    let open_ended = matches!(provider, Provider::Mistral | Provider::DashScope)
        && model != provider.default_live_model()
        && model != provider.default_batch_model();
    if is_meta_model(model) || (!open_ended && provider_supports_model(provider, model, &[], false))
    {
        model
    } else {
        "other"
    }
}

fn resolve_model_with_mode(provider: Provider, listen_params: &mut ListenParams, for_batch: bool) {
    let needs_resolution = match listen_params.model.as_deref() {
        None => true,
        Some(m) if m.is_empty() || is_meta_model(m) => true,
        Some(model) => {
            !provider_supports_model(provider, model, &listen_params.languages, for_batch)
        }
    };

    if needs_resolution {
        let model = if for_batch {
            AdapterKind::from(provider).recommended_model_batch(&listen_params.languages)
        } else {
            AdapterKind::from(provider).recommended_model_live(&listen_params.languages)
        };
        listen_params.model = model.map(|m| m.to_string());
    }
}

pub(super) fn resolve_model_live(provider: Provider, listen_params: &mut ListenParams) {
    resolve_model_with_mode(provider, listen_params, false);
}

pub(super) fn resolve_model_batch(provider: Provider, listen_params: &mut ListenParams) {
    resolve_model_with_mode(provider, listen_params, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use anlg_language::ISO639;

    #[test]
    fn resolve_model_preserves_provider_models_and_falls_back_for_other_providers() {
        let mut soniox = ListenParams {
            model: Some("stt-rt-v5".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Soniox, &mut soniox);
        assert_eq!(soniox.model.as_deref(), Some("stt-rt-v5"));

        let mut deepgram_from_soniox_alias = ListenParams {
            model: Some("stt-rt-v5".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Deepgram, &mut deepgram_from_soniox_alias);
        assert_eq!(deepgram_from_soniox_alias.model.as_deref(), Some("nova-3"));

        let mut deepgram_explicit = ListenParams {
            model: Some("nova-2".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Deepgram, &mut deepgram_explicit);
        assert_eq!(deepgram_explicit.model.as_deref(), Some("nova-2"));

        let mut deepgram_regional = ListenParams {
            model: Some("nova-3-general".to_string()),
            languages: vec!["en-CA".parse().unwrap()],
            ..Default::default()
        };
        resolve_model_live(Provider::Deepgram, &mut deepgram_regional);
        assert_eq!(deepgram_regional.model.as_deref(), Some("nova-3-medical"));

        let mut deepgram_flux_live = ListenParams {
            model: Some("flux-general-multi".to_string()),
            languages: vec![ISO639::En.into(), ISO639::Ja.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Deepgram, &mut deepgram_flux_live);
        assert_eq!(
            deepgram_flux_live.model.as_deref(),
            Some("flux-general-multi")
        );

        let mut deepgram_flux_batch = deepgram_flux_live.clone();
        resolve_model_batch(Provider::Deepgram, &mut deepgram_flux_batch);
        assert_eq!(deepgram_flux_batch.model.as_deref(), Some("nova-3"));

        let mut soniox_from_deepgram_model = ListenParams {
            model: Some("nova-3".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Soniox, &mut soniox_from_deepgram_model);
        assert_eq!(soniox_from_deepgram_model.model, None);

        let mut gladia_solaria3_live = ListenParams {
            model: Some("solaria-3".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::Gladia, &mut gladia_solaria3_live);
        assert_eq!(gladia_solaria3_live.model, None);

        let mut gladia_solaria3_unsupported_lang = ListenParams {
            model: Some("solaria-3".to_string()),
            languages: vec![ISO639::Ja.into()],
            ..Default::default()
        };
        resolve_model_batch(Provider::Gladia, &mut gladia_solaria3_unsupported_lang);
        assert_eq!(gladia_solaria3_unsupported_lang.model, None);

        let mut gladia_solaria3_multi_lang = ListenParams {
            model: Some("solaria-3".to_string()),
            languages: vec![ISO639::En.into(), ISO639::Fr.into()],
            ..Default::default()
        };
        resolve_model_batch(Provider::Gladia, &mut gladia_solaria3_multi_lang);
        assert_eq!(gladia_solaria3_multi_lang.model, None);

        let mut assemblyai_u36_live = ListenParams {
            model: Some("universal-3-6-pro-realtime".to_string()),
            languages: vec![ISO639::En.into()],
            ..Default::default()
        };
        resolve_model_live(Provider::AssemblyAI, &mut assemblyai_u36_live);
        assert_eq!(
            assemblyai_u36_live.model.as_deref(),
            Some("universal-3-6-pro-realtime")
        );

        for (provider, model, for_batch) in [
            (Provider::AssemblyAI, "assemblyai-stt-3-7-realtime", false),
            (Provider::AssemblyAI, "assemblyai-stt-3-7", true),
            (Provider::ElevenLabs, "scribe_v3_live", false),
            (Provider::ElevenLabs, "scribe_v3", true),
        ] {
            let mut params = ListenParams {
                model: Some(model.to_string()),
                languages: vec![ISO639::En.into()],
                ..Default::default()
            };
            if for_batch {
                resolve_model_batch(provider, &mut params);
            } else {
                resolve_model_live(provider, &mut params);
            }
            assert_eq!(params.model.as_deref(), Some(model));
        }

        let mut gladia_solaria1 = ListenParams {
            model: Some("solaria-1".to_string()),
            languages: vec![ISO639::Ja.into()],
            ..Default::default()
        };
        resolve_model_batch(Provider::Gladia, &mut gladia_solaria1);
        assert_eq!(gladia_solaria1.model.as_deref(), Some("solaria-1"));
    }
}
