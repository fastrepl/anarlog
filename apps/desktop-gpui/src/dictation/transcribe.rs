//! Turns a finished recording into text the way shipping's `useRunBatch` does for dictation:
//! the selected speech-to-text provider when it can batch the spoken languages, otherwise Pro
//! cloud transcription or the on-device model. Dictionary terms are the only keywords.

use std::{path::Path, sync::Arc};

use anlg_listener2_core::{BatchEvent, BatchParams, BatchProvider, BatchRuntime, run_batch};
use desktop_runtime::{CancellationToken, Result, ServiceError};
use owhisper_interface::batch::Response;

use super::preview::PreviewConfig;
use crate::meeting::config::{
    Preferences, ProviderKind, ProviderServices, Setup, batch_provider, is_local,
    normalize_keywords, transcription_languages,
};

fn failed(message: impl Into<String>) -> ServiceError {
    ServiceError::Failed(message.into().into())
}

#[derive(Clone, Debug)]
pub struct Target {
    pub provider: BatchProvider,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    /// Set when the fallback replaced the selected provider: shipping's "Using a batch
    /// transcription provider" description.
    pub replaced: Option<String>,
}

impl Target {
    pub fn languages(&self, request: &Request) -> Vec<anlg_language::Language> {
        transcription_languages(
            &self.provider.to_string(),
            &self.model,
            &request.preferences.languages().unwrap_or_default(),
        )
    }

    fn same(&self, other: &Self) -> bool {
        std::mem::discriminant(&self.provider) == std::mem::discriminant(&other.provider)
            && self.model == other.model
    }
}

/// The selected provider as batch transcription sees it.
pub struct Selected {
    pub target: Option<Target>,
    pub label: String,
    /// It can transcribe the spoken languages on this platform.
    pub supported: bool,
    /// An on-device model this platform cannot run.
    pub unavailable_here: bool,
}

/// Shipping's batch target choice; `fallback` is Pro cloud or the on-device model.
pub fn choose(selected: Selected, fallback: Option<Target>) -> Result<Target> {
    let use_selected = selected.supported
        || fallback
            .as_ref()
            .zip(selected.target.as_ref())
            .is_some_and(|(fallback, target)| fallback.same(target));
    let target = if use_selected {
        selected.target.clone().or(fallback)
    } else {
        fallback.map(|fallback| Target {
            replaced: Some(format!(
                "{} is not available for batch transcription. Using {} instead.",
                selected.label,
                match fallback.provider {
                    BatchProvider::Anarlog => "Pro cloud transcription",
                    BatchProvider::Soniqo => "Soniqo batch transcription",
                    _ => "on-device transcription",
                }
            )),
            ..fallback
        })
    };
    target.ok_or_else(|| {
        failed(if selected.target.is_some() && !selected.unavailable_here {
            format!(
                "{} is not available for batch transcription with the selected languages. Choose languages it supports, or configure another speech-to-text provider.",
                selected.label
            )
        } else {
            format!(
                "{} is not available for batch transcription on this platform. Configure a batch-capable speech-to-text provider.",
                selected.label
            )
        })
    })
}

const LOCAL_AVAILABLE: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

fn language_provider(provider: &str) -> &str {
    match provider {
        "local_file" => "anarlog",
        "custom" | "cloudflare_workers_ai" => "deepgram",
        "apple_speech" => "apple-speech",
        provider => provider,
    }
}

/// Settings dictation reads when it starts.
pub struct Request {
    pub preferences: Preferences,
}

impl Request {
    pub fn keywords(&self) -> Vec<String> {
        let mut keywords = self
            .preferences
            .strings("personalization_dictionary_terms")
            .unwrap_or_default();
        normalize_keywords(&mut keywords);
        keywords
    }

    pub fn languages(&self) -> Vec<anlg_language::Language> {
        transcription_languages(
            &self.preferences.text("current_stt_provider"),
            &self.preferences.text("current_stt_model"),
            &self.preferences.languages().unwrap_or_default(),
        )
    }
}

/// The live preview connection, when the selected provider resolves.
pub async fn preview(services: &ProviderServices, request: &Request) -> Option<PreviewConfig> {
    let connection = services
        .connection(&request.preferences, ProviderKind::Stt, false)
        .await
        .ok()?;
    Some(PreviewConfig {
        provider: connection.provider,
        base_url: connection.base_url,
        api_key: connection.api_key,
        params: owhisper_interface::ListenParams {
            model: Some(connection.model),
            channels: 1,
            sample_rate: super::recorder::SAMPLE_RATE,
            languages: request.languages(),
            keywords: request.keywords(),
            num_speakers: Some(1),
            ..Default::default()
        },
    })
}

pub(crate) async fn target(services: &ProviderServices, request: &Request) -> Result<Target> {
    let preferences = &request.preferences;
    let provider = preferences.text("current_stt_provider");
    let model = preferences.text("current_stt_model");
    let label = if model.is_empty() && provider.is_empty() {
        "the selected speech-to-text provider".to_owned()
    } else if model.is_empty() {
        provider.clone()
    } else {
        model.clone()
    };
    let unavailable_here = if provider == "local_file" || model == "local-file" {
        crate::product::local::whisper::unavailable().is_some()
    } else {
        is_local(&provider, &model) && !LOCAL_AVAILABLE
    };
    let batch = batch_provider(&provider, &model).ok();
    // Without a fallback, a choice that needs setup names its fix.
    let mut setup = provider.is_empty().then_some(Setup::Provider);
    let target = match (&batch, unavailable_here) {
        (Some(batch), false) => {
            match services
                .connection(preferences, ProviderKind::Stt, true)
                .await
            {
                Ok(connection) => Some(Target {
                    provider: batch.clone(),
                    model: connection.model,
                    base_url: connection.base_url,
                    api_key: connection.api_key,
                    replaced: None,
                }),
                Err(error) if provider == "scaleway" => return Err(error),
                Err(error) => {
                    setup = setup.or(Setup::of(&error));
                    None
                }
            }
        }
        _ => None,
    };
    let languages_supported = anlg_listener2_core::is_supported_languages_batch(
        language_provider(&provider),
        Some(&model),
        &request.languages(),
    )
    .unwrap_or(true);
    let supported = target.is_some() && languages_supported;
    let fallback = if supported {
        None
    } else if setup == Some(Setup::Provider) || provider == "zoom_scribe" {
        // Without a provider choice, only an engine already on this device that handles the
        // languages may run, as when Record starts: never Pro cloud, and never a download.
        services
            .ready_on_device(preferences, true)
            .await
            .and_then(|connection| {
                Some(Target {
                    provider: batch_provider(&connection.provider, &connection.model).ok()?,
                    model: connection.model,
                    base_url: connection.base_url,
                    api_key: connection.api_key,
                    replaced: None,
                })
            })
    } else {
        let cloud = (services.cloud)()
            .await
            .ok()
            .filter(|access| access.is_paid && !access.access_token.is_empty());
        match cloud {
            Some(access) => Some(Target {
                provider: BatchProvider::Anarlog,
                model: "cloud".into(),
                base_url: format!("{}/stt", services.api_url.trim_end_matches('/')),
                api_key: access.access_token,
                replaced: None,
            }),
            None if LOCAL_AVAILABLE => Some(Target {
                provider: BatchProvider::Soniqo,
                model: "soniqo-parakeet-batch".into(),
                base_url: "soniqo://local".into(),
                api_key: String::new(),
                replaced: None,
            }),
            None => None,
        }
    };
    // An on-device model that only needs downloading must not send the audio to Pro cloud.
    if setup == Some(Setup::Model)
        && is_local(&provider, &model)
        && languages_supported
        && fallback
            .as_ref()
            .is_some_and(|fallback| matches!(fallback.provider, BatchProvider::Anarlog))
    {
        return Err(Setup::Model.into());
    }
    choose(
        Selected {
            target,
            label,
            supported,
            unavailable_here,
        },
        fallback,
    )
    .map_err(|error| setup.map_or(error, Into::into))
}

struct Batch(CancellationToken);

impl BatchRuntime for Batch {
    fn emit(&self, _: BatchEvent) {}
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

pub async fn transcribe(
    services: &ProviderServices,
    request: &Request,
    owner: &str,
    path: &Path,
    cancellation: CancellationToken,
) -> Result<String> {
    let target = target(services, request).await?;
    let provider = target.provider.to_string();
    let languages = target.languages(request);
    let params = BatchParams {
        session_id: owner.into(),
        provider: target.provider,
        file_path: path
            .to_str()
            .ok_or_else(|| failed("Audio path is not valid UTF-8."))?
            .into(),
        model: Some(target.model),
        base_url: target.base_url,
        api_key: target.api_key,
        languages,
        keywords: request.keywords(),
        num_speakers: Some(1),
        min_speakers: None,
        max_speakers: None,
        known_speakers: Vec::new(),
    };
    let output = tokio::select! {
        _ = cancellation.cancelled() => return Err(ServiceError::Cancelled),
        result = run_batch(Arc::new(Batch(cancellation.clone())), params) => {
            result.map_err(|error| {
                if cancellation.is_cancelled() {
                    return ServiceError::Cancelled;
                }
                let message = error.to_string();
                crate::telemetry::capture_operational_error_with_code(
                    "dictation",
                    Some("provider"),
                    &message,
                    Some(&provider),
                    Some(error.kind().as_str()),
                );
                failed(message)
            })?
        }
    };
    Ok(text(&output.response))
}

/// The recording's words in spoken order as one line.
pub fn text(response: &Response) -> String {
    let mut words: Vec<_> = response
        .results
        .channels
        .iter()
        .filter_map(|channel| channel.alternatives.first())
        .flat_map(|alternative| alternative.words.iter())
        .collect();
    words.sort_by(|a, b| a.start.total_cmp(&b.start));
    let joined = if words.is_empty() {
        response
            .results
            .channels
            .iter()
            .filter_map(|channel| channel.alternatives.first())
            .map(|alternative| alternative.transcript.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        words
            .iter()
            .map(|word| word.punctuated_word.as_deref().unwrap_or(&word.word))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let text = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if response.metadata["provider"] == "zoom_scribe" {
        owhisper_client::ZoomScribeAdapter::normalize_transcript(
            &text,
            response.metadata["model"].as_str().unwrap_or_default(),
        )
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(provider: BatchProvider, model: &str) -> Target {
        Target {
            provider,
            model: model.into(),
            base_url: "https://example.test".into(),
            api_key: "key".into(),
            replaced: None,
        }
    }

    fn selected(target: Option<Target>, supported: bool) -> Selected {
        Selected {
            target,
            label: "nova-3".into(),
            supported,
            unavailable_here: false,
        }
    }

    #[test]
    fn the_selected_provider_is_used_only_when_it_supports_the_languages() {
        let deepgram = target(BatchProvider::Deepgram, "nova-3");
        let cloud = target(BatchProvider::Anarlog, "cloud");
        let model = |target: Result<Target>| target.unwrap().model;
        assert_eq!(
            model(choose(
                selected(Some(deepgram.clone()), true),
                Some(cloud.clone())
            )),
            "nova-3"
        );
        let replaced =
            choose(selected(Some(deepgram.clone()), false), Some(cloud.clone())).unwrap();
        assert_eq!(replaced.model, "cloud");
        assert_eq!(
            replaced.replaced.as_deref(),
            Some(
                "nova-3 is not available for batch transcription. Using Pro cloud transcription instead."
            )
        );
        assert_eq!(model(choose(selected(None, false), Some(cloud))), "cloud");
        let error = choose(selected(Some(deepgram), false), None).unwrap_err();
        assert!(error.to_string().contains(
            "nova-3 is not available for batch transcription with the selected languages"
        ));
        let mut local = selected(Some(target(BatchProvider::Soniqo, "soniqo-x")), false);
        local.unavailable_here = true;
        assert!(
            choose(local, None)
                .unwrap_err()
                .to_string()
                .contains("on this platform")
        );
    }

    #[test]
    fn a_transcript_without_word_timings_is_still_pasted() {
        let response: Response = serde_json::from_value(serde_json::json!({
            "metadata": {"provider": "zoom_scribe", "model": "zoom-scribe-multilingual"},
            "results": {"channels": [{"alternatives": [{
                "transcript": "Large recording.",
                "confidence": 1.0,
                "words": []
            }]}]}
        }))
        .unwrap();
        assert_eq!(text(&response), "Large recording.");
    }

    #[test]
    fn words_are_joined_in_spoken_order() {
        let mut response: Response = serde_json::from_value(serde_json::json!({
            "metadata": {},
            "results": {"channels": [{"alternatives": [{
                "transcript": "",
                "confidence": 1.0,
                "words": [
                    {"word": "world", "punctuated_word": "world.", "start": 0.6, "end": 0.9, "confidence": 1.0, "speaker": null},
                    {"word": "hello", "punctuated_word": "Hello", "start": 0.1, "end": 0.5, "confidence": 1.0, "speaker": null},
                    {"word": " ", "start": 0.55, "end": 0.56, "confidence": 1.0, "speaker": null}
                ]
            }]}]}
        }))
        .unwrap();
        assert_eq!(text(&response), "Hello world.");
        response.metadata =
            serde_json::json!({"provider": "zoom_scribe", "model": "zoom-scribe-zh"});
        let words = &mut response.results.channels[0].alternatives[0].words;
        words[0].punctuated_word = Some("知 道。".into());
        words[1].punctuated_word = Some("我 不".into());
        assert_eq!(text(&response), "我不知道。");
    }
}
