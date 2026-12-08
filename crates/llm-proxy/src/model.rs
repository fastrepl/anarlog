use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub const MODEL_KEY_DEFAULT: &str = "default";
pub const MODEL_KEY_TOOL_CALLING: &str = "tool_calling";
pub const MODEL_KEY_AUDIO: &str = "audio";
pub(crate) const MODEL_LATEST_SONNET: &str = "~anthropic/claude-sonnet-latest";

/// OpenRouter models a client may request by id. Any other requested model
/// falls back to the task's default routing.
pub const SELECTABLE_MODELS: &[&str] = &[
    MODEL_LATEST_SONNET,
    "~anthropic/claude-opus-latest",
    "~anthropic/claude-fable-latest",
    "~anthropic/claude-haiku-latest",
    "~openai/gpt-sol-latest",
    "~openai/gpt-astra-latest",
    "~openai/gpt-terra-latest",
    "~openai/gpt-luna-latest",
    "~google/gemini-pro-latest",
    "~google/gemini-flash-latest",
    "~google/gemini-neon-latest",
    "~google/gemini-hydrogen-latest",
    "~google/gemini-carbon-latest",
    "~x-ai/grok-latest",
    "~moonshotai/kimi-latest",
    "~moonshotai/kimi-pro-latest",
    "~deepseek/deepseek-pro-latest",
    "~deepseek/deepseek-flash-latest",
    "~z-ai/glm-latest",
    "~z-ai/glm-flash-latest",
];

const EU_DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5.5";
const EU_GEMINI_NEON: &str = "google/gemini-4-neon";
pub(crate) const EU_GEMINI_HYDROGEN: &str = "google/gemini-4-hydrogen";

/// `eu.openrouter.ai` rejects the `~…-latest` aliases and serves only models with an
/// EU endpoint, so EU deployments map each selectable id to a concrete EU slug. Grok,
/// Kimi, DeepSeek Pro and the Gemini Pro and Flash families have no EU endpoint.
const EU_SELECTABLE_MODELS: &[(&str, &str)] = &[
    (MODEL_LATEST_SONNET, EU_DEFAULT_MODEL),
    ("~anthropic/claude-opus-latest", "anthropic/claude-opus-5.5"),
    (
        "~anthropic/claude-haiku-latest",
        "anthropic/claude-haiku-5.5",
    ),
    ("~openai/gpt-sol-latest", "openai/gpt-6.2-sol"),
    ("~openai/gpt-astra-latest", "openai/gpt-6.2-astra"),
    ("~openai/gpt-terra-latest", "openai/gpt-6.1-terra"),
    ("~openai/gpt-luna-latest", "openai/gpt-6-luna"),
    (EU_GEMINI_NEON, EU_GEMINI_NEON),
    (EU_GEMINI_HYDROGEN, EU_GEMINI_HYDROGEN),
    (
        "~deepseek/deepseek-flash-latest",
        "deepseek/deepseek-v4.1-flash-1017",
    ),
    ("~z-ai/glm-latest", "z-ai/glm-5.3"),
    ("~z-ai/glm-flash-latest", "z-ai/glm-5.3-flash"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct SelectableModel {
    pub id: &'static str,
    pub label: &'static str,
    pub input_modalities: &'static [&'static str],
    pub object: &'static str,
    pub owned_by: &'static str,
}

/// Hosted Anarlog Pro selectable models in display order, starting with `"Auto"`.
pub const ANARLOG_MODELS: &[SelectableModel] = &[
    SelectableModel {
        id: "Auto",
        label: "Pro (Cloud)",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "anarlog",
    },
    SelectableModel {
        id: MODEL_LATEST_SONNET,
        label: "Claude Sonnet",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "anthropic",
    },
    SelectableModel {
        id: "~anthropic/claude-opus-latest",
        label: "Claude Opus",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "anthropic",
    },
    SelectableModel {
        id: "~anthropic/claude-fable-latest",
        label: "Claude Fable",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "anthropic",
    },
    SelectableModel {
        id: "~anthropic/claude-haiku-latest",
        label: "Claude Haiku",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "anthropic",
    },
    SelectableModel {
        id: "~openai/gpt-sol-latest",
        label: "GPT Sol",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "openai",
    },
    SelectableModel {
        id: "~openai/gpt-astra-latest",
        label: "GPT Astra",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "openai",
    },
    SelectableModel {
        id: "~openai/gpt-terra-latest",
        label: "GPT Terra",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "openai",
    },
    SelectableModel {
        id: "~openai/gpt-luna-latest",
        label: "GPT Luna",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "openai",
    },
    SelectableModel {
        id: "~google/gemini-pro-latest",
        label: "Gemini Pro",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: "~google/gemini-flash-latest",
        label: "Gemini Flash",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: "~google/gemini-neon-latest",
        label: "Gemini Neon",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: "~google/gemini-hydrogen-latest",
        label: "Gemini Hydrogen",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: "~google/gemini-carbon-latest",
        label: "Gemini Carbon",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: "~x-ai/grok-latest",
        label: "Grok",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "x-ai",
    },
    SelectableModel {
        id: "~moonshotai/kimi-latest",
        label: "Kimi",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "moonshotai",
    },
    SelectableModel {
        id: "~moonshotai/kimi-pro-latest",
        label: "Kimi Pro",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "moonshotai",
    },
    SelectableModel {
        id: "~deepseek/deepseek-pro-latest",
        label: "DeepSeek Pro",
        input_modalities: &["text"],
        object: "model",
        owned_by: "deepseek",
    },
    SelectableModel {
        id: "~deepseek/deepseek-flash-latest",
        label: "DeepSeek Flash",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "deepseek",
    },
    SelectableModel {
        id: "~z-ai/glm-latest",
        label: "GLM",
        input_modalities: &["text"],
        object: "model",
        owned_by: "z-ai",
    },
    SelectableModel {
        id: "~z-ai/glm-flash-latest",
        label: "GLM Flash",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "z-ai",
    },
];

const EU_ONLY_MODELS: &[SelectableModel] = &[
    SelectableModel {
        id: EU_GEMINI_NEON,
        label: "Gemini Neon",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
    SelectableModel {
        id: EU_GEMINI_HYDROGEN,
        label: "Gemini Hydrogen",
        input_modalities: &["text", "image"],
        object: "model",
        owned_by: "google",
    },
];

/// Hosted models an EU deployment offers, in display order, starting with `"Auto"`.
pub fn anarlog_eu_models() -> Vec<SelectableModel> {
    ANARLOG_MODELS
        .iter()
        .chain(EU_ONLY_MODELS)
        .filter(|model| {
            model.id == "Auto" || EU_SELECTABLE_MODELS.iter().any(|(id, _)| *id == model.id)
        })
        .copied()
        .collect()
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    ToSchema,
    strum::Display,
    strum::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum CharTask {
    Chat,
    Enhance,
    Title,
}

pub struct ModelContext {
    pub task: Option<CharTask>,
    pub requested_model: Option<String>,
    pub needs_tool_calling: bool,
    pub has_audio: bool,
}

pub trait ModelResolver: Send + Sync {
    fn resolve(&self, ctx: &ModelContext) -> Vec<String>;
}

#[derive(Clone)]
pub struct StaticModelResolver {
    pub(crate) models: HashMap<String, Vec<String>>,
    selectable: HashMap<&'static str, &'static str>,
}

impl Default for StaticModelResolver {
    fn default() -> Self {
        let mut models = HashMap::new();

        models.insert(CharTask::Chat.to_string(), vec![MODEL_LATEST_SONNET.into()]);
        models.insert(
            CharTask::Title.to_string(),
            vec![MODEL_LATEST_SONNET.into()],
        );
        models.insert(
            CharTask::Enhance.to_string(),
            vec![MODEL_LATEST_SONNET.into()],
        );
        models.insert(
            MODEL_KEY_TOOL_CALLING.to_owned(),
            vec![MODEL_LATEST_SONNET.into()],
        );
        models.insert(
            MODEL_KEY_DEFAULT.to_owned(),
            vec![MODEL_LATEST_SONNET.into()],
        );
        models.insert(
            MODEL_KEY_AUDIO.to_owned(),
            vec![
                "google/gemini-3.1-pro-preview".into(),
                "google/gemini-3.6-flash".into(),
                "mistralai/voxtral-small-24b-2507".into(),
            ],
        );

        Self {
            models,
            selectable: SELECTABLE_MODELS.iter().map(|id| (*id, *id)).collect(),
        }
    }
}

impl StaticModelResolver {
    pub fn eu() -> Self {
        let text_defaults = [
            CharTask::Chat.to_string(),
            CharTask::Title.to_string(),
            CharTask::Enhance.to_string(),
            MODEL_KEY_TOOL_CALLING.to_owned(),
            MODEL_KEY_DEFAULT.to_owned(),
        ]
        .map(|key| (key, vec![EU_DEFAULT_MODEL.to_owned()]));
        let audio = (
            MODEL_KEY_AUDIO.to_owned(),
            vec![
                EU_GEMINI_HYDROGEN.into(),
                "google/gemini-3.5-flash-lite".into(),
                "mistralai/voxtral-small-24b-2507".into(),
            ],
        );

        Self {
            models: text_defaults.into_iter().chain([audio]).collect(),
            selectable: EU_SELECTABLE_MODELS.iter().copied().collect(),
        }
    }

    pub fn with_models(mut self, key: impl Into<String>, models: Vec<String>) -> Self {
        self.models.insert(key.into(), models);
        self
    }

    fn resolve_defaults(&self, ctx: &ModelContext) -> Vec<String> {
        if let Some(models) = ctx.task.and_then(|t| self.models.get(&t.to_string())) {
            return models.clone();
        }

        let key = if ctx.needs_tool_calling {
            MODEL_KEY_TOOL_CALLING
        } else {
            MODEL_KEY_DEFAULT
        };
        self.models.get(key).cloned().unwrap_or_default()
    }
}

impl ModelResolver for StaticModelResolver {
    fn resolve(&self, ctx: &ModelContext) -> Vec<String> {
        if ctx.has_audio
            && let Some(models) = self.models.get(MODEL_KEY_AUDIO)
        {
            return models.clone();
        }

        let defaults = self.resolve_defaults(ctx);
        match ctx
            .requested_model
            .as_deref()
            .and_then(|model| self.selectable.get(model))
        {
            Some(requested) => std::iter::once(requested.to_string())
                .chain(defaults.into_iter().filter(|model| model != requested))
                .collect(),
            None => defaults,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type ResolveTestCase = (
        &'static str,
        Option<CharTask>,
        bool,
        bool,
        Option<(&'static str, Vec<&'static str>)>,
        &'static [&'static str],
    );

    fn run_resolve_test(
        name: &str,
        resolver: StaticModelResolver,
        ctx: ModelContext,
        expected: &[&str],
    ) {
        let models = resolver.resolve(&ctx);
        let expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(models, expected, "{name}");
    }

    #[test]
    fn resolve() {
        let cases: &[ResolveTestCase] = &[
            (
                "by_task",
                Some(CharTask::Chat),
                false,
                false,
                None,
                &[MODEL_LATEST_SONNET],
            ),
            (
                "by_tool_calling",
                None,
                true,
                false,
                None,
                &[MODEL_LATEST_SONNET],
            ),
            ("default", None, false, false, None, &[MODEL_LATEST_SONNET]),
            (
                "task_overrides_tool_calling",
                Some(CharTask::Chat),
                true,
                false,
                None,
                &[MODEL_LATEST_SONNET],
            ),
            (
                "with_models_custom_key",
                Some(CharTask::Enhance),
                false,
                false,
                Some(("enhance", vec!["foo/bar"])),
                &["foo/bar"],
            ),
            (
                "enhance_uses_quality_models",
                Some(CharTask::Enhance),
                false,
                false,
                None,
                &[MODEL_LATEST_SONNET],
            ),
            (
                "audio_overrides_task",
                Some(CharTask::Chat),
                false,
                true,
                None,
                &[
                    "google/gemini-3.1-pro-preview",
                    "google/gemini-3.6-flash",
                    "mistralai/voxtral-small-24b-2507",
                ],
            ),
            (
                "audio_overrides_tool_calling",
                None,
                true,
                true,
                None,
                &[
                    "google/gemini-3.1-pro-preview",
                    "google/gemini-3.6-flash",
                    "mistralai/voxtral-small-24b-2507",
                ],
            ),
        ];

        for (name, task, needs_tool_calling, has_audio, with_models, expected) in cases {
            let mut resolver = StaticModelResolver::default();
            if let Some((key, models)) = with_models {
                resolver =
                    resolver.with_models(*key, models.iter().map(|s| (*s).to_string()).collect());
            }
            run_resolve_test(
                name,
                resolver,
                ModelContext {
                    task: *task,
                    requested_model: None,
                    needs_tool_calling: *needs_tool_calling,
                    has_audio: *has_audio,
                },
                expected,
            );
        }
    }
    #[test]
    fn eu_resolution_never_sends_aliases_or_models_without_eu_endpoints() {
        let resolver = StaticModelResolver::eu();
        let ctx = |requested: Option<&str>, has_audio: bool| ModelContext {
            task: Some(CharTask::Chat),
            requested_model: requested.map(str::to_owned),
            needs_tool_calling: false,
            has_audio,
        };
        let listed: Vec<_> = anarlog_eu_models().iter().map(|model| model.id).collect();
        assert_eq!(listed.len(), EU_SELECTABLE_MODELS.len() + 1);

        for requested in listed.iter().map(|id| Some(*id)).chain([None]) {
            for has_audio in [false, true] {
                for model in resolver.resolve(&ctx(requested, has_audio)) {
                    assert!(!model.starts_with('~'), "{requested:?} resolved to {model}");
                }
            }
        }
        assert_eq!(
            resolver.resolve(&ctx(Some("~anthropic/claude-opus-latest"), false)),
            ["anthropic/claude-opus-5.5", EU_DEFAULT_MODEL],
        );
        for hidden in [
            "~x-ai/grok-latest",
            "~moonshotai/kimi-latest",
            "~deepseek/deepseek-pro-latest",
            "~google/gemini-pro-latest",
            "~google/gemini-flash-latest",
        ] {
            assert!(!listed.contains(&hidden), "{hidden}");
            assert_eq!(
                resolver.resolve(&ctx(Some(hidden), false)),
                [EU_DEFAULT_MODEL]
            );
        }
    }

    #[test]
    fn requested_model_is_used_only_when_selectable() {
        let ctx = |requested: Option<&str>, has_audio: bool| ModelContext {
            task: Some(CharTask::Enhance),
            requested_model: requested.map(str::to_owned),
            needs_tool_calling: false,
            has_audio,
        };
        let resolver = StaticModelResolver::default();

        assert_eq!(
            resolver.resolve(&ctx(Some("~anthropic/claude-opus-latest"), false)),
            vec!["~anthropic/claude-opus-latest", MODEL_LATEST_SONNET],
        );
        assert_eq!(
            resolver.resolve(&ctx(Some("~deepseek/deepseek-pro-latest"), false)),
            vec!["~deepseek/deepseek-pro-latest", MODEL_LATEST_SONNET],
        );
        assert_eq!(
            resolver.resolve(&ctx(Some(MODEL_LATEST_SONNET), false)),
            vec![MODEL_LATEST_SONNET],
        );
        assert_eq!(
            resolver.resolve(&ctx(Some("openai/gpt-5.5-pro"), false)),
            vec![MODEL_LATEST_SONNET],
        );
        assert_eq!(
            resolver.resolve(&ctx(Some("Auto"), false)),
            vec![MODEL_LATEST_SONNET],
        );
        assert_eq!(
            resolver.resolve(&ctx(Some("~anthropic/claude-opus-latest"), true)),
            resolver.resolve(&ctx(None, true)),
        );
    }
}
