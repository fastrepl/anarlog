use std::{collections::HashSet, sync::OnceLock, time::Duration};

use anlg_http::ANARLOG_USER_AGENT;
use futures::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::meeting::config::ProviderKind;

use super::{catalog_remote, provider_catalog};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub const GOOGLE_VERTEX_AI_MODELS: &[&str] = &[
    "google/gemini-3.8-flash",
    "google/gemini-4-hydrogen",
    "google/gemini-4-neon",
    "google/gemini-3.7-flash",
    "google/gemini-3.6-flash",
    "google/gemini-3.5-flash-lite",
    "google/gemini-3.1-pro-preview",
    "google/gemini-3.5-flash",
    "google/gemini-3.1-flash-lite",
];

pub const CLOUDFLARE_WORKERS_AI_MODELS: &[&str] = &[
    "@cf/moonshotai/kimi-k2.7-code",
    "@cf/zai-org/glm-5.2",
    "@cf/moonshotai/kimi-k2.6",
    "@cf/zai-org/glm-4.7-flash",
    "@cf/openai/gpt-oss-120b",
    "@cf/meta/llama-4-scout-17b-16e-instruct",
    "@cf/google/gemma-4-26b-a4b-it",
    "@cf/nvidia/nemotron-3-120b-a12b",
    "@cf/openai/gpt-oss-20b",
    "@cf/qwen/qwen3-30b-a3b-fp8",
    "@cf/mistralai/mistral-small-3.1-24b-instruct",
    "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
];

const CHATGPT_CODEX_CLIENT_VERSION: &str = "0.145.0";

const CLAUDE_SUBSCRIPTION_FALLBACK_MODELS: &[&str] =
    &["claude-sonnet-5-5", "claude-opus-5-5", "claude-haiku-5-5"];
const GROK_SUBSCRIPTION_FALLBACK_MODELS: &[&str] = &["grok-4.7", "grok-4.6", "grok-4.5"];
const COPILOT_SUBSCRIPTION_FALLBACK_MODELS: &[&str] =
    &["gpt-5.5", "claude-sonnet-5", "gemini-3.6-flash"];
const KIMI_CODE_FALLBACK_MODELS: &[&str] = &["kimi-for-coding"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    pub id: String,
    pub label: String,
}

pub fn supports_live_models(kind: ProviderKind, provider: &str) -> bool {
    match kind {
        ProviderKind::Llm => matches!(
            provider,
            "anarlog"
                | "claude"
                | "chatgpt"
                | "grok"
                | "github_copilot"
                | "kimi_code"
                | "openai"
                | "anthropic"
                | "google_generative_ai"
                | "openrouter"
                | "venice"
                | "moonshot"
                | "zai"
                | "deepseek"
                | "alibaba_cloud"
                | "siliconflow"
                | "google_vertex_ai"
                | "azure_ai"
                | "groq"
                | "ollama"
                | "xai"
                | "mistral"
                | "meta"
                | "together"
                | "cohere"
                | "fireworks"
                | "cloudflare_workers_ai"
                | "cerebras"
                | "aimlapi"
                | "scaleway"
                | "lmstudio"
                | "unsloth"
                | "litellm"
                | "custom"
        ),
        ProviderKind::Stt => matches!(
            provider,
            "openrouter"
                | "litellm"
                | "deepgram"
                | "soniox"
                | "elevenlabs"
                | "openai"
                | "groq"
                | "mistral"
                | "fireworks"
                | "together"
                | "scaleway"
                | "siliconflow"
                | "dashscope"
                | "google_generative_ai"
                | "cloudflare_workers_ai"
        ),
    }
}

pub fn fallback_models(kind: ProviderKind, provider: &str) -> Vec<ModelEntry> {
    fallback_models_in(&catalog_remote::effective(), kind, provider)
}

pub fn catalog_label(kind: ProviderKind, provider: &str, model: &str) -> Option<String> {
    catalog_remote::effective()
        .label(catalog_kind(kind), provider, model)
        .map(str::to_owned)
}

fn catalog_kind(kind: ProviderKind) -> catalog_remote::Kind {
    match kind {
        ProviderKind::Llm => catalog_remote::Kind::Llm,
        ProviderKind::Stt => catalog_remote::Kind::Stt,
    }
}

fn fallback_models_in(
    catalog: &catalog_remote::Catalog,
    kind: ProviderKind,
    provider: &str,
) -> Vec<ModelEntry> {
    let listed = dedupe_entries(
        catalog
            .models(catalog_kind(kind), provider)
            .into_iter()
            .map(|(id, label)| ModelEntry {
                id: id.to_owned(),
                label: label.to_owned(),
            })
            .collect(),
    );
    if !listed.is_empty() {
        return listed;
    }
    let ids_as_entries = |ids: &[&str]| -> Vec<ModelEntry> {
        ids.iter()
            .map(|id| ModelEntry {
                id: (*id).to_owned(),
                label: (*id).to_owned(),
            })
            .collect()
    };
    let builtin: Vec<ModelEntry> = match (kind, provider) {
        (ProviderKind::Llm, "anarlog") => provider_catalog::ANARLOG_LLM_MODELS
            .iter()
            .map(|(id, label)| ModelEntry {
                id: (*id).to_owned(),
                label: (*label).to_owned(),
            })
            .collect(),
        (ProviderKind::Llm, "claude") => ids_as_entries(CLAUDE_SUBSCRIPTION_FALLBACK_MODELS),
        (ProviderKind::Llm, "grok") => ids_as_entries(GROK_SUBSCRIPTION_FALLBACK_MODELS),
        (ProviderKind::Llm, "github_copilot") => {
            ids_as_entries(COPILOT_SUBSCRIPTION_FALLBACK_MODELS)
        }
        (ProviderKind::Llm, "kimi_code") => ids_as_entries(KIMI_CODE_FALLBACK_MODELS),
        (ProviderKind::Llm, "google_vertex_ai") => ids_as_entries(GOOGLE_VERTEX_AI_MODELS),
        (ProviderKind::Llm, "cloudflare_workers_ai") => {
            ids_as_entries(CLOUDFLARE_WORKERS_AI_MODELS)
        }
        (ProviderKind::Stt, _) => provider_catalog::stt_models(provider)
            .iter()
            .map(|id| ModelEntry {
                id: (*id).to_owned(),
                label: provider_catalog::stt_model_label(id).to_owned(),
            })
            .collect(),
        _ => Vec::new(),
    };
    builtin
        .into_iter()
        .filter(|entry| !catalog.is_retired(catalog_kind(kind), provider, &entry.id))
        .collect()
}

pub async fn fetch_models(
    kind: ProviderKind,
    provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    cloud_token: Option<&str>,
) -> Vec<ModelEntry> {
    if !supports_live_models(kind, provider) {
        return Vec::new();
    }

    let trimmed_base = base_url.trim().trim_end_matches('/');
    let trimmed_key = api_key.map(str::trim).filter(|value| !value.is_empty());

    match kind {
        ProviderKind::Llm => match provider {
            "anarlog" => {
                if let (false, Some(token)) = (
                    trimmed_base.is_empty(),
                    cloud_token.map(str::trim).filter(|t| !t.is_empty()),
                ) {
                    let url = format!("{trimmed_base}/llm/models");
                    if let Some(body) =
                        get_json(&url, &[("authorization", &format!("Bearer {token}"))]).await
                    {
                        let live = parse_anarlog_models(&body);
                        if !live.is_empty() {
                            return live;
                        }
                    }
                }
                Vec::new()
            }
            "google_vertex_ai" => {
                if let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) {
                    let normalized = normalize_vertex_base(trimmed_base);
                    let headers = [("authorization", format!("Bearer {key}"))];
                    let mut urls = vec![format!("{normalized}/models")];
                    if let Ok(parsed) = reqwest::Url::parse(trimmed_base) {
                        let origin_url = format!(
                            "{}/v1beta1/publishers/google/models",
                            parsed.origin().ascii_serialization()
                        );
                        if !urls.contains(&origin_url) {
                            urls.push(origin_url);
                        }
                    }
                    let fallback_url = format!("{normalized}/publishers/google/models");
                    if !urls.contains(&fallback_url) {
                        urls.push(fallback_url);
                    }
                    for url in urls {
                        if let Some(body) = get_json_owned(&url, &headers).await {
                            let live = parse_vertex_models(&body);
                            if !live.is_empty() {
                                return live;
                            }
                        }
                    }
                }
                Vec::new()
            }
            "cloudflare_workers_ai" => {
                if let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) {
                    let headers = [("authorization", format!("Bearer {key}"))];
                    let openai_url = format!("{trimmed_base}/models");
                    if let Some(body) = get_json_owned(&openai_url, &headers).await {
                        let live = parse_cloudflare_llm_models(&body);
                        if !live.is_empty() {
                            return live;
                        }
                    }
                    let search_base = strip_suffix_ci(trimmed_base, "/v1");
                    let search_url = format!("{search_base}/models/search?task=Text%20Generation");
                    if let Some(body) = get_json_owned(&search_url, &headers).await {
                        let live = parse_cloudflare_llm_models(&body);
                        if !live.is_empty() {
                            return live;
                        }
                    }
                }
                Vec::new()
            }
            "claude" => {
                if let (false, Some(raw)) = (trimmed_base.is_empty(), trimmed_key) {
                    let parsed = crate::meeting::subscription::parse(raw);
                    let token = parsed.as_ref().map_or(raw, |cred| cred.access.as_str());
                    if !token.is_empty() {
                        let url = format!("{trimmed_base}/models");
                        let auth = format!("Bearer {token}");
                        if let Some(body) = get_json(
                            &url,
                            &[
                                ("authorization", &auth),
                                ("anthropic-version", "2023-06-01"),
                                ("anthropic-beta", "oauth-2025-04-20"),
                            ],
                        )
                        .await
                        {
                            let live = parse_openai_like_models(&body, None);
                            if !live.is_empty() {
                                return live;
                            }
                        }
                    }
                }
                Vec::new()
            }
            "chatgpt" => {
                let Some(raw) = trimmed_key else {
                    return Vec::new();
                };
                let parsed = crate::meeting::subscription::parse(raw);
                let token = parsed.as_ref().map_or(raw, |cred| cred.access.as_str());
                if token.is_empty() {
                    return Vec::new();
                }
                if parsed
                    .as_ref()
                    .is_some_and(crate::meeting::subscription::chatgpt_plan::is_plan_credential)
                {
                    let base =
                        crate::meeting::subscription::chatgpt_plan::inference_base(trimmed_base);
                    let auth = format!("Bearer {token}");
                    let Some(body) =
                        get_json(&format!("{base}/models"), &[("authorization", &auth)]).await
                    else {
                        return Vec::new();
                    };
                    return parse_chatgpt_plan_models(&body);
                }
                let endpoint = if trimmed_base.is_empty() || trimmed_base.contains("api.openai.com")
                {
                    crate::meeting::subscription::CHATGPT_API_BASE_URL
                } else {
                    trimmed_base
                };
                let url =
                    format!("{endpoint}/models?client_version={CHATGPT_CODEX_CLIENT_VERSION}");
                let auth = format!("Bearer {token}");
                let account_id = parsed
                    .as_ref()
                    .and_then(|cred| cred.account_id.clone())
                    .or_else(|| crate::meeting::subscription::parse_chatgpt_account_id(token));
                let mut headers: Vec<(&'static str, &str)> = vec![
                    ("authorization", &auth),
                    ("originator", "codex_cli_rs"),
                    ("openai-beta", "responses=experimental"),
                    ("user-agent", "codex_cli_rs"),
                ];
                if let Some(account_id) = account_id.as_deref() {
                    headers.push(("chatgpt-account-id", account_id));
                }
                let Some(body) = get_json(&url, &headers).await else {
                    return Vec::new();
                };
                parse_chatgpt_models(&body)
            }
            "github_copilot" => {
                if let (false, Some(raw)) = (trimmed_base.is_empty(), trimmed_key) {
                    let parsed = crate::meeting::subscription::parse(raw);
                    let token = parsed.as_ref().map_or(raw, |cred| cred.access.as_str());
                    if !token.is_empty() {
                        let url = format!("{trimmed_base}/models");
                        let auth = format!("Bearer {token}");
                        if let Some(body) = get_json(
                            &url,
                            &[
                                ("authorization", &auth),
                                (
                                    "user-agent",
                                    crate::meeting::subscription::COPILOT_USER_AGENT,
                                ),
                                (
                                    "editor-version",
                                    crate::meeting::subscription::COPILOT_EDITOR_VERSION,
                                ),
                                (
                                    "editor-plugin-version",
                                    crate::meeting::subscription::COPILOT_PLUGIN_VERSION,
                                ),
                                (
                                    "copilot-integration-id",
                                    crate::meeting::subscription::COPILOT_INTEGRATION_ID,
                                ),
                            ],
                        )
                        .await
                        {
                            let live = parse_copilot_models(&body);
                            if !live.is_empty() {
                                return live;
                            }
                        }
                    }
                }
                Vec::new()
            }
            "grok" | "kimi_code" => {
                if let (false, Some(raw)) = (trimmed_base.is_empty(), trimmed_key) {
                    let parsed = (provider == "grok")
                        .then(|| crate::meeting::subscription::parse(raw))
                        .flatten();
                    let token = parsed.as_ref().map_or(raw, |cred| cred.access.as_str());
                    if !token.is_empty() {
                        let url = format!("{trimmed_base}/models");
                        let auth = format!("Bearer {token}");
                        if let Some(body) = get_json(&url, &[("authorization", &auth)]).await {
                            let live = parse_openai_like_models(&body, None);
                            if !live.is_empty() {
                                return live;
                            }
                        }
                    }
                }
                Vec::new()
            }
            "anthropic" => {
                let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
                    return Vec::new();
                };
                let url = format!("{trimmed_base}/models");
                let Some(body) = get_json(
                    &url,
                    &[("x-api-key", key), ("anthropic-version", "2023-06-01")],
                )
                .await
                else {
                    return Vec::new();
                };
                parse_openai_like_models(&body, None)
            }
            "google_generative_ai" => {
                let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
                    return Vec::new();
                };
                let url = format!("{trimmed_base}/models");
                let Some(body) = get_json(&url, &[("x-goog-api-key", key)]).await else {
                    return Vec::new();
                };
                parse_google_gemini_llm_models(&body)
            }
            "azure_ai" => {
                let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
                    return Vec::new();
                };
                let url = format!("{trimmed_base}/models");
                let Some(body) = get_json(&url, &[("api-key", key)]).await else {
                    return Vec::new();
                };
                parse_openai_like_models(&body, None)
            }
            "venice" => {
                let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
                    return Vec::new();
                };
                let url = format!("{trimmed_base}/models?type=text");
                let auth = format!("Bearer {key}");
                let Some(body) = get_json(&url, &[("authorization", &auth)]).await else {
                    return Vec::new();
                };
                parse_openai_like_models(&body, None)
            }
            "lmstudio" => {
                if trimmed_base.is_empty() {
                    return Vec::new();
                }
                let mut headers = Vec::new();
                let auth = trimmed_key.map(|key| format!("Bearer {key}"));
                if let Some(auth) = auth.as_deref() {
                    headers.push(("authorization", auth));
                }
                let native_url = lmstudio_native_models_url(trimmed_base);
                let compat_url = format!("{trimmed_base}/models");
                let (native_body, compat_body) = if compat_url == native_url {
                    (get_json(&native_url, &headers).await, None)
                } else {
                    tokio::join!(
                        get_json(&native_url, &headers),
                        get_json(&compat_url, &headers)
                    )
                };
                parse_lmstudio_models(native_body.as_ref(), compat_body.as_ref())
            }
            "ollama" => {
                if trimmed_base.is_empty() {
                    return Vec::new();
                }
                let mut headers = Vec::new();
                let auth = trimmed_key.map(|key| format!("Bearer {key}"));
                if let Some(auth) = auth.as_deref() {
                    headers.push(("authorization", auth));
                }
                fetch_ollama_models_within(REQUEST_TIMEOUT, trimmed_base, &headers).await
            }
            "custom" | "litellm" => {
                let Some(body) = get_gateway_models(base_url, trimmed_key).await else {
                    return Vec::new();
                };
                let filter = if provider == "litellm" {
                    is_litellm_chat_item
                } else {
                    is_custom_chat_item
                };
                parse_openai_like_models(&body, Some(filter))
            }
            _ => {
                let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
                    return Vec::new();
                };
                let Some(url) =
                    crate::meeting::provider::openai_compat_endpoint(base_url, "models")
                else {
                    return Vec::new();
                };
                let auth = format!("Bearer {key}");
                let Some(body) = get_json(&url, &[("authorization", &auth)]).await else {
                    return Vec::new();
                };
                let filter = match provider {
                    "openai" => Some(is_openai_chat_item as fn(&str, &Value) -> bool),
                    "mistral" => Some(is_mistral_chat_item as fn(&str, &Value) -> bool),
                    "together" => Some(is_together_chat_item as fn(&str, &Value) -> bool),
                    "aimlapi" => Some(is_aimlapi_chat_item as fn(&str, &Value) -> bool),
                    "scaleway" => Some(is_scaleway_chat_item as fn(&str, &Value) -> bool),
                    _ => None,
                };
                parse_openai_like_models(&body, filter)
            }
        },
        ProviderKind::Stt if provider == "litellm" => {
            let Some(body) = get_gateway_models(base_url, trimmed_key).await else {
                return Vec::new();
            };
            parse_openai_like_models(&body, Some(is_litellm_transcription_item))
        }
        ProviderKind::Stt => fetch_stt_models(provider, trimmed_base, trimmed_key).await,
    }
}

pub async fn fetch_openrouter_models(
    kind: ProviderKind,
    base_url: &str,
    key: Option<&str>,
) -> Option<Vec<ModelEntry>> {
    let key = key.map(str::trim).filter(|key| !key.is_empty())?;
    let mut url = reqwest::Url::parse(&crate::meeting::provider::openai_compat_endpoint(
        base_url,
        "models/user",
    )?)
    .ok()?;
    let filter: fn(&str, &Value) -> bool = match kind {
        ProviderKind::Llm => is_openrouter_chat_item,
        ProviderKind::Stt => {
            url.set_query(Some("output_modalities=transcription"));
            is_openrouter_transcription_item
        }
    };
    let auth = format!("Bearer {key}");
    let body = get_json(url.as_str(), &[("authorization", &auth)]).await?;
    openai_like_items(&body)?;
    Some(parse_openai_like_models(&body, Some(filter)))
}

async fn get_gateway_models(base_url: &str, key: Option<&str>) -> Option<Value> {
    let url = crate::meeting::provider::openai_compat_endpoint(base_url, "models")?;
    let auth = key.map(|key| format!("Bearer {key}"));
    let headers: Vec<(&'static str, &str)> = auth
        .as_deref()
        .map(|auth| ("authorization", auth))
        .into_iter()
        .collect();
    get_json(&url, &headers).await
}

async fn fetch_stt_models(
    provider: &str,
    trimmed_base: &str,
    trimmed_key: Option<&str>,
) -> Vec<ModelEntry> {
    let (false, Some(key)) = (trimmed_base.is_empty(), trimmed_key) else {
        return Vec::new();
    };
    let origin = match reqwest::Url::parse(trimmed_base) {
        Ok(url) => url.origin().ascii_serialization(),
        Err(_) => return Vec::new(),
    };
    let bearer = format!("Bearer {key}");
    let deepgram_token = format!("Token {key}");

    type SttParser = fn(&Value) -> Vec<String>;
    type SttRequestSpec<'a> = (String, Vec<(&'static str, &'a str)>, SttParser);

    let (url, headers, parser): SttRequestSpec<'_> = match provider {
        "deepgram" => {
            let url = if trimmed_base.ends_with("/v1") {
                format!("{trimmed_base}/models")
            } else {
                format!("{trimmed_base}/v1/models")
            };
            (
                url,
                vec![("authorization", &deepgram_token)],
                parse_deepgram_stt_ids,
            )
        }
        "soniox" => (
            format!("{}/v1/models", strip_suffix_ci(trimmed_base, "/v1")),
            vec![("authorization", &bearer)],
            parse_soniox_stt_ids,
        ),
        "elevenlabs" => (
            format!("{}/v1/models", strip_suffix_ci(trimmed_base, "/v1")),
            vec![("xi-api-key", key)],
            parse_elevenlabs_stt_ids,
        ),
        "openai" => (
            format!("{trimmed_base}/models"),
            vec![("authorization", &bearer)],
            parse_openai_stt_ids,
        ),
        "groq" => (
            format!("{trimmed_base}/models"),
            vec![("authorization", &bearer)],
            parse_groq_stt_ids,
        ),
        "mistral" => (
            format!("{trimmed_base}/models"),
            vec![("authorization", &bearer)],
            parse_mistral_stt_ids,
        ),
        "fireworks" => (
            format!("{origin}/inference/v1/models"),
            vec![("authorization", &bearer)],
            parse_fireworks_stt_ids,
        ),
        "together" => (
            format!("{trimmed_base}/models"),
            vec![("authorization", &bearer)],
            parse_together_stt_ids,
        ),
        "scaleway" => (
            format!("{trimmed_base}/models"),
            vec![("authorization", &bearer)],
            parse_scaleway_stt_ids,
        ),
        "siliconflow" => (
            format!("{trimmed_base}/models?sub_type=audio"),
            vec![("authorization", &bearer)],
            parse_all_openai_ids,
        ),
        "dashscope" => (
            format!(
                "{}/compatible-mode/v1/models",
                strip_suffix_ci(trimmed_base, "/compatible-mode/v1")
            ),
            vec![("authorization", &bearer)],
            parse_dashscope_stt_ids,
        ),
        "google_generative_ai" => (
            format!("{trimmed_base}/models"),
            vec![("x-goog-api-key", key)],
            parse_google_stt_ids,
        ),
        "cloudflare_workers_ai" => (
            format!(
                "{}/models/search?task=Automatic%20Speech%20Recognition",
                strip_suffix_ci(trimmed_base, "/v1")
            ),
            vec![("authorization", &bearer)],
            parse_cloudflare_stt_ids,
        ),
        _ => return Vec::new(),
    };

    let Some(body) = get_json(&url, &headers).await else {
        return Vec::new();
    };
    dedupe_ids(parser(&body))
        .into_iter()
        .map(|id| ModelEntry {
            label: provider_catalog::stt_model_label(&id).to_owned(),
            id,
        })
        .collect()
}

fn http_client(url: &reqwest::Url) -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    static LOOPBACK_CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let loopback = url.host_str().is_some_and(anlg_http::is_loopback_host);
    if loopback { &LOOPBACK_CLIENT } else { &CLIENT }
        .get_or_init(|| {
            let builder = reqwest::Client::builder()
                .user_agent(ANARLOG_USER_AGENT)
                .timeout(REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none());
            #[cfg(test)]
            let builder = builder.pool_max_idle_per_host(0);
            if loopback {
                builder.no_proxy()
            } else {
                builder
            }
            .build()
            .ok()
        })
        .as_ref()
}

fn validate_url(raw: &str, has_credentials: bool) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http"
            && (!has_credentials || super::providers::is_private_network_url(&url)));
    allowed.then_some(url)
}

async fn get_json_owned(url: &str, headers: &[(&'static str, String)]) -> Option<Value> {
    let borrowed: Vec<(&'static str, &str)> =
        headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    get_json(url, &borrowed).await
}

async fn get_json(url: &str, headers: &[(&'static str, &str)]) -> Option<Value> {
    let parsed = validate_url(url, !headers.is_empty())?;
    let client = http_client(&parsed)?;
    let mut request = client.get(parsed);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    read_limited_json(request.send().await.ok()?).await
}

async fn post_json(url: &str, headers: &[(&'static str, &str)], body: &Value) -> Option<Value> {
    let parsed = validate_url(url, !headers.is_empty())?;
    let client = http_client(&parsed)?;
    let mut request = client.post(parsed).json(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    read_limited_json(request.send().await.ok()?).await
}

async fn read_limited_json(mut response: reqwest::Response) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

fn lmstudio_native_models_url(trimmed_base: &str) -> String {
    let base = trimmed_base.trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/api/v1") {
        format!("{base}/models")
    } else {
        format!("{}/api/v1/models", strip_suffix_ci(base, "/v1"))
    }
}

fn parse_lmstudio_models(
    native_body: Option<&Value>,
    compat_body: Option<&Value>,
) -> Vec<ModelEntry> {
    let mut embedding_ids = HashSet::new();
    let mut native_entries = Vec::new();

    if let Some(items) = native_body
        .and_then(|body| body.get("models"))
        .and_then(Value::as_array)
    {
        for item in items {
            let key = item
                .get("key")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let loaded_ids: Vec<&str> = item
                .get("loaded_instances")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|instance| instance.get("id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .collect();

            if !is_lmstudio_chat_item(key, item) {
                if !key.is_empty() {
                    embedding_ids.insert(key.to_owned());
                }
                embedding_ids.extend(loaded_ids.into_iter().map(str::to_owned));
                continue;
            }

            let display = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty());
            if !loaded_ids.is_empty() {
                for id in loaded_ids {
                    let label = if id == key { display.unwrap_or(id) } else { id };
                    native_entries.push(ModelEntry {
                        id: id.to_owned(),
                        label: label.to_owned(),
                    });
                }
            } else if !key.is_empty() {
                native_entries.push(ModelEntry {
                    id: key.to_owned(),
                    label: display.unwrap_or(key).to_owned(),
                });
            }
        }
        native_entries = dedupe_entries(native_entries);
    }

    if let Some(body) = compat_body.filter(|body| openai_like_items(body).is_some()) {
        return parse_openai_like_models(body, Some(is_lmstudio_chat_item))
            .into_iter()
            .filter(|entry| !embedding_ids.contains(&entry.id))
            .collect();
    }

    native_entries
}

fn is_lmstudio_chat_item(_id: &str, item: &Value) -> bool {
    let Some(model_type) = item.get("type").and_then(Value::as_str) else {
        return true;
    };
    let lower = model_type.trim().to_ascii_lowercase();
    lower.is_empty() || matches!(lower.as_str(), "llm" | "vlm" | "chat" | "text")
}

async fn fetch_ollama_models_within(
    deadline: Duration,
    trimmed_base: &str,
    headers: &[(&'static str, &str)],
) -> Vec<ModelEntry> {
    tokio::time::timeout(deadline, async {
        let url = format!("{trimmed_base}/models");
        let mut entries = if let Some(body) = get_json(&url, headers).await {
            parse_openai_like_models(&body, None)
        } else {
            Vec::new()
        };
        if entries.is_empty() {
            let tags_base = strip_suffix_ci(trimmed_base, "/v1");
            let tags_url = format!("{tags_base}/api/tags");
            if let Some(body) = get_json(&tags_url, headers).await {
                entries = parse_ollama_tags(&body);
            }
        }
        if entries.is_empty() {
            return Vec::new();
        }
        let show_base = strip_suffix_ci(trimmed_base, "/v1");
        let show_url = format!("{show_base}/api/show");
        stream::iter(entries)
            .map(|entry| {
                let show_url = &show_url;
                async move {
                    let body = json!({ "model": entry.id });
                    let keep = match post_json(show_url, headers, &body).await {
                        Some(info) => info
                            .get("capabilities")
                            .and_then(Value::as_array)
                            .is_none_or(|caps| {
                                caps.iter().any(|cap| cap.as_str() == Some("completion"))
                            }),
                        None => true,
                    };
                    keep.then_some(entry)
                }
            })
            .buffered(4)
            .filter_map(|entry| async move { entry })
            .collect()
            .await
    })
    .await
    .unwrap_or_default()
}

fn strip_suffix_ci<'a>(value: &'a str, suffix: &str) -> &'a str {
    let lower = value.to_ascii_lowercase();
    if lower.ends_with(&suffix.to_ascii_lowercase()) {
        &value[..value.len() - suffix.len()]
    } else {
        value
    }
}

fn normalize_vertex_base(base_url: &str) -> String {
    strip_suffix_ci(strip_suffix_ci(base_url, "/chat/completions"), "/endpoints")
        .trim_end_matches('/')
        .to_owned()
}

fn dedupe_entries(entries: Vec<ModelEntry>) -> Vec<ModelEntry> {
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter(|entry| !entry.id.is_empty() && seen.insert(entry.id.clone()))
        .collect()
}

fn dedupe_ids(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect()
}

fn parse_chatgpt_models(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            if item.get("visibility").and_then(Value::as_str) == Some("hide") {
                return None;
            }
            let slug = item.get("slug").and_then(Value::as_str)?.trim();
            (!slug.is_empty()).then(|| ModelEntry {
                id: slug.to_owned(),
                label: slug.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_chatgpt_plan_models(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter(|item| item.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|item| {
            let slug = item.get("slug").and_then(Value::as_str)?.trim();
            let label = item
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(slug);
            (!slug.is_empty()).then(|| ModelEntry {
                id: slug.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_copilot_models(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            if item.get("model_picker_enabled").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let id = item.get("id").and_then(Value::as_str)?.trim();
            (!id.is_empty()).then(|| ModelEntry {
                id: id.to_owned(),
                label: id.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_anarlog_models(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let label = item
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(id);
            Some(ModelEntry {
                id: id.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn is_vertex_non_chat_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    [
        "embed",
        "veo",
        "imagen",
        "lyria",
        "sora",
        "tts",
        "whisper",
        "dall-e",
        "audio",
        "image",
        "imagine",
        "realtime",
        "transcribe",
        "moderation",
        "rerank",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn parse_vertex_models(body: &Value) -> Vec<ModelEntry> {
    let items = body
        .get("models")
        .or_else(|| body.get("publisherModels"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            let raw = item
                .get("name")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)?
                .trim();
            if raw.is_empty() {
                return None;
            }
            let model_name = if let Some(idx) = raw.find("/models/") {
                &raw[idx + "/models/".len()..]
            } else {
                raw
            };
            if is_vertex_non_chat_id(model_name) {
                return None;
            }
            let id = if model_name.starts_with("google/") {
                model_name.to_owned()
            } else {
                format!("google/{model_name}")
            };
            let label = item
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(&id)
                .to_owned();
            Some(ModelEntry { id, label })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_cloudflare_llm_models(body: &Value) -> Vec<ModelEntry> {
    if let Some(items) = body.get("data").and_then(Value::as_array) {
        let entries = items
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_str)?.trim();
                (!id.is_empty() && !is_non_chat_cf_id(id)).then(|| ModelEntry {
                    id: id.to_owned(),
                    label: id.to_owned(),
                })
            })
            .collect();
        return dedupe_entries(entries);
    }
    if let Some(items) = body.get("result").and_then(Value::as_array) {
        let entries = items
            .iter()
            .filter_map(|item| {
                let task = item
                    .get("task")
                    .and_then(|task| task.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !task.is_empty() && !task.contains("text generation") {
                    return None;
                }
                let id = item
                    .get("name")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)?
                    .trim();
                (!id.is_empty() && !is_non_chat_cf_id(id)).then(|| ModelEntry {
                    id: id.to_owned(),
                    label: id.to_owned(),
                })
            })
            .collect();
        return dedupe_entries(entries);
    }
    Vec::new()
}

fn is_non_chat_cf_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    [
        "embed",
        "bge-",
        "rerank",
        "whisper",
        "tts",
        "flux",
        "stable-diffusion",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn openai_like_items(body: &Value) -> Option<&[Value]> {
    body.get("data")
        .and_then(Value::as_array)
        .or_else(|| body.get("models").and_then(Value::as_array))
        .or_else(|| body.as_array())
        .map(Vec::as_slice)
}

fn parse_openai_like_models(
    body: &Value,
    filter: Option<fn(&str, &Value) -> bool>,
) -> Vec<ModelEntry> {
    let Some(items) = openai_like_items(body) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            let id = non_empty_str(Some(item))
                .or_else(|| non_empty_str(item.get("id")))
                .or_else(|| non_empty_str(item.get("key")))
                .or_else(|| non_empty_str(item.get("name")))
                .or_else(|| non_empty_str(item.get("model")))?;
            if id.len() > 512
                || id.contains(['\r', '\n'])
                || filter.is_some_and(|pred| !pred(id, item))
            {
                return None;
            }
            let label = non_empty_str(item.get("display_name"))
                .or_else(|| non_empty_str(item.get("name")))
                .filter(|label| !label.contains(['\r', '\n']))
                .unwrap_or(id);
            Some(ModelEntry {
                id: id.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn is_openai_chat_item(id: &str, _item: &Value) -> bool {
    let lower = id.to_ascii_lowercase();
    ![
        "whisper",
        "tts-",
        "dall-e",
        "gpt-image",
        "embedding",
        "moderation",
        "babbage",
        "davinci",
        "transcribe",
        "realtime",
        "audio-preview",
        "sora",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_mistral_chat_item(id: &str, item: &Value) -> bool {
    if let Some(flag) = item
        .get("capabilities")
        .and_then(|caps| caps.get("completion_chat"))
        .and_then(Value::as_bool)
    {
        return flag;
    }
    !is_vertex_non_chat_id(id)
}

fn serves_openrouter_endpoint(item: &Value, endpoint: &str) -> bool {
    item["endpoints"].as_array().is_none_or(|endpoints| {
        endpoints
            .iter()
            .filter_map(Value::as_str)
            .any(|path| path.trim_end_matches('/').ends_with(endpoint))
    })
}

fn is_openrouter_chat_item(_id: &str, item: &Value) -> bool {
    serves_openrouter_endpoint(item, "/chat/completions")
}

fn is_openrouter_transcription_item(_id: &str, item: &Value) -> bool {
    serves_openrouter_endpoint(item, "/audio/transcriptions")
}

fn is_custom_chat_item(_id: &str, item: &Value) -> bool {
    if item
        .get("capabilities")
        .and_then(|caps| caps.get("completion_chat"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }
    for field in ["type", "mode"] {
        if let Some(kind) = item
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && matches!(
                kind.to_ascii_lowercase().as_str(),
                "embedding"
                    | "embeddings"
                    | "audio"
                    | "audio_transcription"
                    | "audio_speech"
                    | "transcription"
                    | "stt"
                    | "speech"
                    | "tts"
                    | "image"
                    | "image_generation"
                    | "moderation"
                    | "rerank"
                    | "reranking"
                    | "video"
                    | "video_generation"
            )
        {
            return false;
        }
    }
    true
}

fn is_litellm_chat_item(id: &str, item: &Value) -> bool {
    !id.contains('*') && matches!(item["mode"].as_str(), None | Some("chat" | "responses"))
}

fn is_litellm_transcription_item(id: &str, item: &Value) -> bool {
    !id.contains('*') && item["mode"].as_str() == Some("audio_transcription")
}

fn is_together_chat_item(id: &str, item: &Value) -> bool {
    if let Some(model_type) = item
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return model_type.eq_ignore_ascii_case("chat");
    }
    !is_vertex_non_chat_id(id)
}

fn is_aimlapi_chat_item(_: &str, item: &Value) -> bool {
    item["type"] == "openai/chat-completions"
}

fn is_scaleway_chat_item(id: &str, item: &Value) -> bool {
    let model = id.rsplit('/').next().unwrap_or(id).to_ascii_lowercase();
    is_custom_chat_item(id, item)
        && !is_vertex_non_chat_id(id)
        && !model.starts_with("bge-")
        && !model.starts_with("lightonocr-")
}

fn parse_google_gemini_llm_models(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.trim();
            let id = name.strip_prefix("models/").unwrap_or(name);
            let lower = id.to_ascii_lowercase();
            if !lower.starts_with("gemini") && !lower.starts_with("gemma") {
                return None;
            }
            if ["embedding", "imagen", "veo", "tts", "aqa", "bisociative"]
                .iter()
                .any(|needle| lower.contains(needle))
            {
                return None;
            }
            if let Some(methods) = item
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
            {
                let supports_generate = methods
                    .iter()
                    .any(|m| m.as_str() == Some("generateContent"));
                if !supports_generate {
                    return None;
                }
            }
            let label = item
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(id);
            Some(ModelEntry {
                id: id.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_ollama_tags(body: &Value) -> Vec<ModelEntry> {
    let Some(items) = body.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entries = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.trim();
            (!name.is_empty()).then(|| ModelEntry {
                id: name.to_owned(),
                label: name.to_owned(),
            })
        })
        .collect();
    dedupe_entries(entries)
}

fn parse_deepgram_stt_ids(body: &Value) -> Vec<String> {
    body.get("stt")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("canonical_name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| item.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_soniox_stt_ids(body: &Value) -> Vec<String> {
    body.get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_str)?.trim();
                    (!id.is_empty() && !id.to_ascii_lowercase().starts_with("stt-async-"))
                        .then(|| id.to_owned())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_elevenlabs_stt_ids(body: &Value) -> Vec<String> {
    let items = body
        .as_array()
        .or_else(|| body.get("models").and_then(Value::as_array));
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("model_id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let stt_capable = item.get("can_do_speech_to_text").and_then(Value::as_bool)
                == Some(true)
                || id.to_ascii_lowercase().contains("scribe");
            stt_capable.then(|| id.to_owned())
        })
        .collect()
}

fn parse_filtered_openai_ids(body: &Value, needles: &[&str]) -> Vec<String> {
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let lower = id.to_ascii_lowercase();
            (!id.is_empty() && needles.iter().any(|n| lower.contains(n))).then(|| id.to_owned())
        })
        .collect()
}

fn parse_openai_stt_ids(body: &Value) -> Vec<String> {
    parse_filtered_openai_ids(body, &["whisper", "transcribe"])
}

fn parse_scaleway_stt_ids(body: &Value) -> Vec<String> {
    parse_filtered_openai_ids(body, &["whisper"])
}

fn parse_groq_stt_ids(body: &Value) -> Vec<String> {
    parse_filtered_openai_ids(body, &["whisper", "asr", "transcribe"])
}

fn is_tts_id(lower_id: &str) -> bool {
    lower_id
        .split(['-', '_', '/'])
        .any(|segment| segment == "tts")
        || lower_id.contains("text-to-speech")
}

fn is_mistral_stt_item(item: &Value, lower_id: &str) -> bool {
    if let Some(caps) = item.get("audio_transcription_capabilities") {
        return match caps {
            Value::Null | Value::Bool(false) => false,
            Value::Array(arr) => !arr.is_empty(),
            _ => true,
        };
    }
    if let Some(flag) = item
        .get("capabilities")
        .and_then(|c| c.get("audio_transcription"))
        .and_then(Value::as_bool)
    {
        return flag;
    }
    !is_tts_id(lower_id)
        && (lower_id.contains("voxtral")
            || lower_id.contains("transcribe")
            || lower_id.contains("asr"))
}

fn parse_mistral_stt_ids(body: &Value) -> Vec<String> {
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let lower = id.to_ascii_lowercase();
            (!id.is_empty() && is_mistral_stt_item(item, &lower)).then(|| id.to_owned())
        })
        .collect()
}

fn parse_fireworks_stt_ids(body: &Value) -> Vec<String> {
    parse_filtered_openai_ids(body, &["whisper", "asr", "transcribe", "speech", "audio"])
}

fn parse_together_stt_ids(body: &Value) -> Vec<String> {
    let items = body
        .as_array()
        .or_else(|| body.get("data").and_then(Value::as_array));
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let model_type = item
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            if model_type.is_some_and(|t| t.eq_ignore_ascii_case("transcribe")) {
                return Some(id.to_owned());
            }
            if model_type.is_some_and(|t| !t.eq_ignore_ascii_case("audio")) {
                return None;
            }
            let lower = id.to_ascii_lowercase();
            (!is_tts_id(&lower)
                && ["whisper", "asr", "transcribe"]
                    .iter()
                    .any(|needle| lower.contains(needle)))
            .then(|| id.to_owned())
        })
        .collect()
}

fn parse_all_openai_ids(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_dashscope_stt_ids(body: &Value) -> Vec<String> {
    parse_filtered_openai_ids(
        body,
        &[
            "asr",
            "transcribe",
            "sensevoice",
            "paraformer",
            "whisper",
            "audio",
        ],
    )
}

fn parse_google_stt_ids(body: &Value) -> Vec<String> {
    body.get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let raw = item.get("name").and_then(Value::as_str)?.trim();
                    let id = raw.strip_prefix("models/").unwrap_or(raw);
                    let lower = id.to_ascii_lowercase();
                    (lower.contains("gemini")
                        && (lower.contains("transcribe") || lower.contains("live")))
                    .then(|| id.to_owned())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_cloudflare_stt_ids(body: &Value) -> Vec<String> {
    body.get("result")
        .or_else(|| body.get("data"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| item.get("id").and_then(Value::as_str))?
                        .trim();
                    matches!(
                        id.to_ascii_lowercase().as_str(),
                        "@cf/deepgram/nova-3" | "@cf/deepgram/flux"
                    )
                    .then(|| id.to_owned())
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    #[tokio::test]
    async fn anarlog_llm_fetches_live_models_and_returns_none_on_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/llm/models"))
            .and(header("authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "Auto", "label": "Pro (Cloud)" },
                    { "id": "~openai/gpt-live-new", "label": "GPT Live New" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let live = fetch_models(
            ProviderKind::Llm,
            "anarlog",
            &server.uri(),
            None,
            Some("tok-1"),
        )
        .await;
        assert_eq!(
            live,
            vec![
                ModelEntry {
                    id: "Auto".into(),
                    label: "Pro (Cloud)".into()
                },
                ModelEntry {
                    id: "~openai/gpt-live-new".into(),
                    label: "GPT Live New".into()
                }
            ]
        );

        let failed = fetch_models(
            ProviderKind::Llm,
            "anarlog",
            "http://127.0.0.1:9",
            None,
            Some("tok-1"),
        )
        .await;
        assert!(failed.is_empty());
    }

    #[tokio::test]
    async fn openai_and_anthropic_llm_require_key_and_parse_models() {
        assert!(
            fetch_models(
                ProviderKind::Llm,
                "openai",
                "http://127.0.0.1:9/v1",
                None,
                None,
            )
            .await
            .is_empty()
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer oa-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "gpt-5" },
                    { "id": "whisper-1" }
                ]
            })))
            .mount(&server)
            .await;

        let openai = fetch_models(
            ProviderKind::Llm,
            "openai",
            &format!("{}/v1", server.uri()),
            Some("oa-key"),
            None,
        )
        .await;
        assert_eq!(
            openai,
            vec![ModelEntry {
                id: "gpt-5".into(),
                label: "gpt-5".into(),
            }]
        );

        let anth_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "sk-ant"))
            .and(header("anthropic-version", "2023-06-01"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "claude-sonnet-4-6", "display_name": "Claude Sonnet 4.6" }
                ]
            })))
            .mount(&anth_server)
            .await;

        let anthropic = fetch_models(
            ProviderKind::Llm,
            "anthropic",
            &format!("{}/v1", anth_server.uri()),
            Some("sk-ant"),
            None,
        )
        .await;
        assert_eq!(
            anthropic,
            vec![ModelEntry {
                id: "claude-sonnet-4-6".into(),
                label: "Claude Sonnet 4.6".into(),
            }]
        );
    }

    #[tokio::test]
    async fn stt_discovery_supports_deepgram_elevenlabs_and_soniox() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Token dg-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "stt": [
                    { "name": "general", "canonical_name": "nova-3-general" }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("xi-api-key", "xi-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "model_id": "eleven_multilingual_v2", "can_do_text_to_speech": true },
                { "model_id": "eleven_english_sts_v2", "can_do_text_to_speech": false },
                { "model_id": "scribe_v3", "can_do_text_to_speech": false },
                { "model_id": "scribe_v3_live" },
                { "model_id": "scribe_v2", "can_do_text_to_speech": false },
                { "model_id": "scribe_v2_realtime" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer sx-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{ "id": "stt-rt-v5" }, { "id": "stt-async-v5" }]
            })))
            .mount(&server)
            .await;

        assert_eq!(
            fetch_models(
                ProviderKind::Stt,
                "deepgram",
                &format!("{}/v1", server.uri()),
                Some("dg-key"),
                None,
            )
            .await
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
            vec!["nova-3-general"]
        );
        let elevenlabs = fetch_models(
            ProviderKind::Stt,
            "elevenlabs",
            &server.uri(),
            Some("xi-key"),
            None,
        )
        .await;
        assert_eq!(
            elevenlabs
                .iter()
                .map(|m| (m.id.as_str(), m.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("scribe_v3", "Scribe v3"),
                ("scribe_v3_live", "Scribe v3 Live"),
                ("scribe_v2", "Scribe V2"),
                ("scribe_v2_realtime", "Scribe V2 Realtime"),
            ]
        );
        assert_eq!(
            fallback_models(ProviderKind::Stt, "assemblyai")
                .iter()
                .take(2)
                .map(|m| (m.id.as_str(), m.label.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("assemblyai-stt-3-7", "STT 3.7"),
                ("assemblyai-stt-3-7-realtime", "STT 3.7 Realtime"),
            ]
        );
        assert_eq!(
            fetch_models(
                ProviderKind::Stt,
                "soniox",
                &server.uri(),
                Some("sx-key"),
                None,
            )
            .await
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
            vec!["stt-rt-v5"]
        );
    }

    #[tokio::test]
    async fn rejects_non_https_remote_urls_and_redirects() {
        assert!(validate_url("http://api.openai.com/v1/models", true).is_none());
        assert!(validate_url("http://8.8.8.8/v1/models", true).is_none());
        assert!(validate_url("http://172.32.0.1/v1/models", true).is_none());
        assert!(validate_url("http://[2606:4700::1111]/v1/models", true).is_none());
        for local in [
            "http://localhost:11434/v1/models",
            "http://127.0.0.1:11434/v1/models",
            "http://[::1]:11434/v1/models",
            "http://192.168.1.2:11434/v1/models",
            "http://10.0.0.5:8080/v1/models",
            "http://172.16.4.2/v1/models",
            "http://169.254.10.20/v1/models",
            "http://100.100.1.1:11434/v1/models",
            "http://studio.local:8081/v1/models",
            "http://[fd00::2]:8000/v1/models",
            "http://[fe80::1]:8000/v1/models",
            "http://[::ffff:192.168.1.2]:8000/v1/models",
        ] {
            assert!(
                validate_url(local, true).is_some(),
                "expected local-network URL to be accepted: {local}"
            );
        }
        assert!(validate_url("https://api.openai.com/v1/models", true).is_some());
        assert!(validate_url("http://remote.example/v1/models", false).is_some());
        assert!(validate_url("http://remote.example/v1/models", true).is_none());

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://127.0.0.1:9999/steal"),
            )
            .mount(&server)
            .await;

        assert!(
            fetch_models(
                ProviderKind::Llm,
                "openai",
                &format!("{}/v1", server.uri()),
                Some("oa-key"),
                None,
            )
            .await
            .is_empty()
        );
    }

    #[tokio::test]
    async fn vertex_prediction_base_falls_back_to_origin_publisher_models() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/v1/projects/p/locations/global/endpoints/openapi/models",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/publishers/google/models"))
            .and(header("authorization", "Bearer vtx-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "publisherModels": [
                    { "name": "publishers/google/models/gemini-2.5-pro" },
                    { "name": "publishers/google/models/veo-3.0-generate-001" },
                    { "name": "publishers/google/models/imagen-3.0-generate-002" }
                ]
            })))
            .mount(&server)
            .await;

        let models = fetch_models(
            ProviderKind::Llm,
            "google_vertex_ai",
            &format!(
                "{}/v1/projects/p/locations/global/endpoints/openapi",
                server.uri()
            ),
            Some("vtx-key"),
            None,
        )
        .await;
        assert_eq!(
            models,
            vec![ModelEntry {
                id: "google/gemini-2.5-pro".into(),
                label: "google/gemini-2.5-pro".into(),
            }]
        );
    }

    #[tokio::test]
    async fn ollama_filters_non_completion_models_via_show() {
        use wiremock::matchers::body_json;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "llama3.2:latest" },
                    { "id": "nomic-embed-text:latest" }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .and(body_json(serde_json::json!({ "model": "llama3.2:latest" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "capabilities": ["completion", "tools"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .and(body_json(
                serde_json::json!({ "model": "nomic-embed-text:latest" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "capabilities": ["embedding"]
            })))
            .mount(&server)
            .await;

        let models = fetch_models(
            ProviderKind::Llm,
            "ollama",
            &format!("{}/v1", server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            models,
            vec![ModelEntry {
                id: "llama3.2:latest".into(),
                label: "llama3.2:latest".into(),
            }]
        );
    }

    #[test]
    fn stt_filters_exclude_mistral_tts_and_cloudflare_whisper() {
        let mistral = parse_mistral_stt_ids(&serde_json::json!({
            "data": [
                { "id": "voxtral-mini-2602" },
                { "id": "voxtral-mini-tts-3-0" },
                { "id": "custom-stt", "audio_transcription_capabilities": { "realtime": true } },
                { "id": "voxtral-disabled", "capabilities": { "audio_transcription": false } }
            ]
        }));
        assert_eq!(mistral, vec!["voxtral-mini-2602", "custom-stt"]);

        let cloudflare = parse_cloudflare_stt_ids(&serde_json::json!({
            "result": [
                { "name": "@cf/deepgram/nova-3" },
                { "name": "@cf/deepgram/flux" },
                { "name": "@cf/openai/whisper" },
                { "name": "@cf/openai/whisper-large-v3-turbo" }
            ]
        }));
        assert_eq!(cloudflare, vec!["@cf/deepgram/nova-3", "@cf/deepgram/flux"]);
    }

    #[tokio::test]
    async fn mistral_llm_filters_by_completion_chat_and_non_chat_ids() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {
                        "id": "mistral-large-latest",
                        "capabilities": { "completion_chat": true }
                    },
                    {
                        "id": "mistral-embed-capable",
                        "capabilities": { "completion_chat": false }
                    },
                    { "id": "mistral-embed" }
                ]
            })))
            .mount(&server)
            .await;

        let models = fetch_models(
            ProviderKind::Llm,
            "mistral",
            &server.uri(),
            Some("m-key"),
            None,
        )
        .await;
        assert_eq!(
            models,
            vec![ModelEntry {
                id: "mistral-large-latest".into(),
                label: "mistral-large-latest".into(),
            }]
        );
    }

    #[test]
    fn together_stt_filters_out_audio_tts_models() {
        let together = parse_together_stt_ids(&serde_json::json!([
            { "id": "openai/whisper-large-v3", "type": "transcribe" },
            { "id": "distil-whisper/distil-large-v3", "type": "audio" },
            { "id": "hexgrad/Kokoro-82M", "type": "audio" },
            { "id": "vendor/text-to-speech-v1", "type": "audio" },
            { "id": "meta-llama/Llama-3.3-70B", "type": "chat" }
        ]));
        assert_eq!(
            together,
            vec!["openai/whisper-large-v3", "distil-whisper/distil-large-v3"]
        );
    }

    #[tokio::test]
    async fn together_llm_filters_by_chat_type_and_non_chat_ids() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer tg-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                    "type": "chat",
                    "display_name": "Llama 3.3 70B"
                },
                { "id": "openai/whisper-large-v3", "type": "transcribe" },
                { "id": "cartesia/sonic", "type": "audio" },
                { "id": "togethercomputer/m2-bert-80M-8k-retrieval", "type": "embedding" },
                { "id": "black-forest-labs/FLUX.1-schnell", "type": "image" },
                { "id": "Salesforce/Llama-Rank-V1", "type": "rerank" },
                { "id": "meta-llama/Llama-Guard-4-12B", "type": "moderation" },
                { "id": "meta-llama/Meta-Llama-3-8B", "type": "language" },
                { "id": "custom/untyped-chat-model" },
                { "id": "custom/untyped-whisper" }
            ])))
            .mount(&server)
            .await;

        let models = fetch_models(
            ProviderKind::Llm,
            "together",
            &server.uri(),
            Some("tg-key"),
            None,
        )
        .await;
        assert_eq!(
            models,
            vec![
                ModelEntry {
                    id: "meta-llama/Llama-3.3-70B-Instruct-Turbo".into(),
                    label: "Llama 3.3 70B".into(),
                },
                ModelEntry {
                    id: "custom/untyped-chat-model".into(),
                    label: "custom/untyped-chat-model".into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn aimlapi_lists_only_chat_completions_with_the_user_key() {
        let server = MockServer::start().await;
        assert!(
            fetch_models(
                ProviderKind::Llm,
                "aimlapi",
                &server.uri(),
                Some(" "),
                Some("cloud-token")
            )
            .await
            .is_empty()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer llm-key"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[
                    {"id":"deepgram/nova-3","type":"stt"},
                    {"id":"openai/gpt-4.1-mini","type":"openai/responses"},
                    {"id":"openai/gpt-4.1-mini","type":"openai/chat-completions"},
                    {"id":"image-model","type":"image"}
                ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let models = fetch_models(
            ProviderKind::Llm,
            "aimlapi",
            &server.uri(),
            Some("llm-key"),
            None,
        )
        .await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "openai/gpt-4.1-mini");
    }

    #[tokio::test]
    async fn scaleway_lists_chat_models_for_intelligence_and_whisper_for_transcription() {
        let server = MockServer::start().await;
        for kind in [ProviderKind::Llm, ProviderKind::Stt] {
            assert!(
                fetch_models(
                    kind,
                    "scaleway",
                    &server.uri(),
                    Some("  "),
                    Some("cloud-token")
                )
                .await
                .is_empty()
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer scw-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "llama-3.3-70b-instruct", "object": "model", "owned_by": "meta" },
                    { "id": "bge-multilingual-gemma2", "object": "model", "owned_by": "baai" },
                    { "id": "lightonocr-3-0.8b", "object": "model", "owned_by": "lighton" },
                    { "id": "mistral-small-3.2-24b-instruct-2506", "object": "model", "owned_by": "mistral" },
                    { "id": "whisper-large-v3", "object": "model", "owned_by": "openai" },
                    { "id": "qwen3-embedding-8b", "object": "model", "owned_by": "qwen" },
                    { "id": "gpt-oss-120b", "object": "model", "owned_by": "openai" }
                ]
            })))
            .mount(&server)
            .await;

        let llm = fetch_models(
            ProviderKind::Llm,
            "scaleway",
            &server.uri(),
            Some("scw-key"),
            None,
        )
        .await;
        assert_eq!(
            llm.iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "llama-3.3-70b-instruct",
                "mistral-small-3.2-24b-instruct-2506",
                "gpt-oss-120b",
            ]
        );

        let stt = fetch_models(
            ProviderKind::Stt,
            "scaleway",
            &server.uri(),
            Some("scw-key"),
            None,
        )
        .await;
        assert_eq!(
            stt,
            vec![ModelEntry {
                id: "whisper-large-v3".into(),
                label: "Whisper Large V3".into(),
            }]
        );
    }

    #[tokio::test]
    async fn lmstudio_excludes_embeddings_and_keeps_untyped_openai_models() {
        assert!(!supports_live_models(ProviderKind::Llm, "azure_openai"));

        let native_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    { "type": "llm", "key": "qwen2.5-7b-instruct" },
                    { "type": "embeddings", "key": "text-embedding-nomic" }
                ]
            })))
            .mount(&native_server)
            .await;

        let native_models = fetch_models(
            ProviderKind::Llm,
            "lmstudio",
            &format!("{}/v1", native_server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            native_models,
            vec![ModelEntry {
                id: "qwen2.5-7b-instruct".into(),
                label: "qwen2.5-7b-instruct".into(),
            }]
        );

        let embed_only_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    { "type": "embeddings", "key": "text-embedding-nomic" }
                ]
            })))
            .mount(&embed_only_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "text-embedding-nomic" }]
            })))
            .mount(&embed_only_server)
            .await;
        assert!(
            fetch_models(
                ProviderKind::Llm,
                "lmstudio",
                &format!("{}/v1", embed_only_server.uri()),
                None,
                None,
            )
            .await
            .is_empty()
        );

        let compat_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "legacy-untyped-model" },
                    { "id": "nomic-embed", "type": "embedding" }
                ]
            })))
            .mount(&compat_server)
            .await;
        let compat_models = fetch_models(
            ProviderKind::Llm,
            "lmstudio",
            &format!("{}/v1", compat_server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            compat_models,
            vec![ModelEntry {
                id: "legacy-untyped-model".into(),
                label: "legacy-untyped-model".into(),
            }]
        );

        let alias_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    {
                        "type": "llm",
                        "key": "qwen/qwen2.5-7b",
                        "loaded_instances": [{ "id": "meeting-assistant" }]
                    },
                    {
                        "type": "embedding",
                        "key": "bge-m3",
                        "loaded_instances": [{ "id": "vec-alias" }]
                    }
                ]
            })))
            .mount(&alias_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "meeting-assistant" },
                    { "id": "vec-alias" },
                    { "id": "bge-m3" }
                ]
            })))
            .mount(&alias_server)
            .await;
        let alias_models = fetch_models(
            ProviderKind::Llm,
            "lmstudio",
            &format!("{}/v1", alias_server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            alias_models,
            vec![ModelEntry {
                id: "meeting-assistant".into(),
                label: "meeting-assistant".into(),
            }]
        );
    }

    #[tokio::test]
    async fn lmstudio_empty_compat_catalog_does_not_offer_unloaded_models() {
        let native_body = serde_json::json!({
            "models": [
                {
                    "type": "llm",
                    "key": "qwen2.5-7b-instruct",
                    "loaded_instances": []
                },
                {
                    "type": "embedding",
                    "key": "bge-m3",
                    "loaded_instances": [{ "id": "bge-m3" }]
                }
            ]
        });

        for compat_data in [
            serde_json::json!([]),
            serde_json::json!([{ "id": "bge-m3" }]),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(native_body.clone()))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "object": "list",
                    "data": compat_data
                })))
                .mount(&server)
                .await;

            assert!(
                fetch_models(
                    ProviderKind::Llm,
                    "lmstudio",
                    &format!("{}/v1", server.uri()),
                    None,
                    None,
                )
                .await
                .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn ollama_discovery_enforces_single_overall_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(50))
                    .set_body_json(serde_json::json!({
                        "data": [
                            { "id": "m1" },
                            { "id": "m2" },
                            { "id": "m3" },
                            { "id": "m4" },
                            { "id": "m5" },
                            { "id": "m6" }
                        ]
                    })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(serde_json::json!({ "capabilities": ["completion"] })),
            )
            .mount(&server)
            .await;

        let started = std::time::Instant::now();
        let models = fetch_ollama_models_within(
            Duration::from_millis(80),
            &format!("{}/v1", server.uri()),
            &[],
        )
        .await;
        assert!(models.is_empty());
        assert!(started.elapsed() < Duration::from_millis(300));
    }

    #[tokio::test]
    async fn subscription_model_discovery_uses_provider_headers_and_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(wiremock::matchers::query_param(
                "client_version",
                CHATGPT_CODEX_CLIENT_VERSION,
            ))
            .and(header("authorization", "Bearer chatgpt-tok"))
            .and(header("chatgpt-account-id", "acct_123"))
            .and(header("user-agent", "codex_cli_rs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    { "slug": "gpt-5.4", "visibility": "list" },
                    { "slug": "internal-hidden", "visibility": "hide" }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let chatgpt_cred = serde_json::json!({
            "type": "oauth",
            "refresh": "r",
            "access": "chatgpt-tok",
            "expires": 9999999999999_u64,
            "accountId": "acct_123"
        })
        .to_string();
        assert_eq!(
            fetch_models(
                ProviderKind::Llm,
                "chatgpt",
                &server.uri(),
                Some(&chatgpt_cred),
                None,
            )
            .await,
            vec![ModelEntry {
                id: "gpt-5.4".into(),
                label: "gpt-5.4".into(),
            }]
        );

        let plan_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer plan-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    { "slug": "gpt-plan", "display_name": "GPT Plan", "visibility": "list" },
                    { "slug": "gpt-unlisted", "display_name": "Unlisted", "visibility": "none" }
                ]
            })))
            .expect(1)
            .mount(&plan_server)
            .await;
        let plan_cred = serde_json::json!({
            "type": "oauth",
            "refresh": "r",
            "access": "plan-tok",
            "expires": 9999999999999_u64,
            "clientId": "oaiapp_test"
        })
        .to_string();
        assert_eq!(
            fetch_models(
                ProviderKind::Llm,
                "chatgpt",
                &format!("{}/v1", plan_server.uri()),
                Some(&plan_cred),
                None,
            )
            .await,
            vec![ModelEntry {
                id: "gpt-plan".into(),
                label: "GPT Plan".into(),
            }]
        );
        let plan_request = &plan_server.received_requests().await.unwrap()[0];
        assert!(!plan_request.headers.contains_key("originator"));
        assert!(!plan_request.headers.contains_key("chatgpt-account-id"));

        let claude_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer claude-tok"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(header("anthropic-beta", "oauth-2025-04-20"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "claude-sonnet-5", "display_name": "Claude Sonnet 5" }]
            })))
            .expect(1)
            .mount(&claude_server)
            .await;
        let claude_cred = serde_json::json!({
            "type": "oauth",
            "refresh": "r",
            "access": "claude-tok",
            "expires": 9999999999999_u64
        })
        .to_string();
        assert_eq!(
            fetch_models(
                ProviderKind::Llm,
                "claude",
                &claude_server.uri(),
                Some(&claude_cred),
                None,
            )
            .await,
            vec![ModelEntry {
                id: "claude-sonnet-5".into(),
                label: "Claude Sonnet 5".into(),
            }]
        );

        let copilot_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer copilot-tok"))
            .and(header(
                "user-agent",
                crate::meeting::subscription::COPILOT_USER_AGENT,
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "gpt-5.5", "model_picker_enabled": true },
                    { "id": "text-embedding-3-small", "model_picker_enabled": false }
                ]
            })))
            .expect(1)
            .mount(&copilot_server)
            .await;
        let copilot_cred = serde_json::json!({
            "type": "oauth",
            "refresh": "gho_1",
            "access": "copilot-tok",
            "expires": 9999999999999_u64
        })
        .to_string();
        assert_eq!(
            fetch_models(
                ProviderKind::Llm,
                "github_copilot",
                &copilot_server.uri(),
                Some(&copilot_cred),
                None,
            )
            .await,
            vec![ModelEntry {
                id: "gpt-5.5".into(),
                label: "gpt-5.5".into(),
            }]
        );
    }

    #[tokio::test]
    async fn custom_llm_discovers_gateway_models_and_degrades_gracefully() {
        assert!(supports_live_models(ProviderKind::Llm, "custom"));
        assert!(!supports_live_models(ProviderKind::Stt, "custom"));

        let keyed_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/openai/v1/models"))
            .and(header("authorization", "Bearer gw-key"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "anthropic/claude-sonnet-4" },
                    { "id": "openai/gpt-5", "name": "GPT-5" },
                    { "id": "gemini-2.5-pro" },
                    { "id": "bad\nmodel" }
                ]
            })))
            .expect(1)
            .mount(&keyed_server)
            .await;

        let keyed_models = fetch_models(
            ProviderKind::Llm,
            "custom",
            &format!("{}/openai/v1/", keyed_server.uri()),
            Some("gw-key"),
            None,
        )
        .await;
        assert_eq!(
            keyed_models,
            vec![
                ModelEntry {
                    id: "anthropic/claude-sonnet-4".into(),
                    label: "anthropic/claude-sonnet-4".into(),
                },
                ModelEntry {
                    id: "openai/gpt-5".into(),
                    label: "GPT-5".into(),
                },
                ModelEntry {
                    id: "gemini-2.5-pro".into(),
                    label: "gemini-2.5-pro".into(),
                },
            ]
        );

        let keyless_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": null,
                "models": [
                    { "id": "anthropic/claude-opus-4", "display_name": "Claude Opus 4" },
                    { "model": "local/qwen3-32b" }
                ]
            })))
            .expect(1)
            .mount(&keyless_server)
            .await;

        let keyless_models = fetch_models(
            ProviderKind::Llm,
            "custom",
            &format!("{}/v1///", keyless_server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            keyless_models,
            vec![
                ModelEntry {
                    id: "anthropic/claude-opus-4".into(),
                    label: "Claude Opus 4".into(),
                },
                ModelEntry {
                    id: "local/qwen3-32b".into(),
                    label: "local/qwen3-32b".into(),
                },
            ]
        );
        let keyless_requests = keyless_server.received_requests().await.unwrap();
        assert_eq!(keyless_requests.len(), 1);
        assert!(
            !keyless_requests[0]
                .headers
                .contains_key(reqwest::header::AUTHORIZATION),
            "keyless custom gateway requests must not send an Authorization header"
        );

        let array_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "openai/gpt-4.1" },
                { "id": "local/chat-model", "type": "chat" },
                { "id": "nomic-embed", "type": "embedding" },
                { "id": "whisper-gateway", "mode": "audio_transcription" },
                { "id": "no-chat-cap", "capabilities": { "completion_chat": false } },
                "magpie/fast-route"
            ])))
            .expect(1)
            .mount(&array_server)
            .await;

        let array_models = fetch_models(
            ProviderKind::Llm,
            "custom",
            &format!("{}/v1/chat/completions/", array_server.uri()),
            None,
            None,
        )
        .await;
        assert_eq!(
            array_models,
            vec![
                ModelEntry {
                    id: "openai/gpt-4.1".into(),
                    label: "openai/gpt-4.1".into(),
                },
                ModelEntry {
                    id: "local/chat-model".into(),
                    label: "local/chat-model".into(),
                },
                ModelEntry {
                    id: "magpie/fast-route".into(),
                    label: "magpie/fast-route".into(),
                },
            ]
        );

        let error_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing/models"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&error_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/malformed/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>not json</html>"))
            .mount(&error_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/empty/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&error_server)
            .await;

        for suffix in ["/missing", "/malformed", "/empty"] {
            assert!(
                fetch_models(
                    ProviderKind::Llm,
                    "custom",
                    &format!("{}{suffix}", error_server.uri()),
                    None,
                    None,
                )
                .await
                .is_empty(),
                "expected graceful empty fallback for {suffix}"
            );
        }
        assert!(
            fetch_models(
                ProviderKind::Llm,
                "custom",
                "http://remote.example/v1",
                Some("sk-must-not-leak"),
                None,
            )
            .await
            .is_empty()
        );
    }

    fn catalog_model(id: &str, kind: &str, label: &str, route: Value, listed: bool) -> Value {
        json!({
            "id": id,
            "kind": kind,
            "label": label,
            "route_ids": { "deepgram": route },
            "listed": { "anarlog": listed, "char": true },
            "deprecated": null,
            "retired": null
        })
    }

    fn deepgram_catalog(models: Vec<Value>) -> catalog_remote::Catalog {
        serde_json::from_value(json!({
            "schema_version": 1,
            "models": models,
            "defaults": { "anarlog": {
                "llm": null,
                "stt_live": null,
                "stt_recorded": null,
                "providers": { "deepgram": { "stt": "nova-3-general" } }
            } }
        }))
        .unwrap()
    }

    #[test]
    fn catalog_lists_replace_builtin_lists_with_the_preselected_model_first() {
        let catalog = deepgram_catalog(vec![
            catalog_model(
                "deepgram/flux",
                "stt",
                "Flux",
                json!("flux-general-en"),
                true,
            ),
            catalog_model(
                "deepgram/nova-3",
                "stt",
                "Nova 3",
                json!("nova-3-general"),
                true,
            ),
            catalog_model("deepgram/nova-2", "stt", "Nova 2", json!("nova-2"), false),
            catalog_model("deepgram/whisper", "stt", "Whisper", Value::Null, true),
            catalog_model("deepgram/chat", "llm", "Chat", json!("chat"), true),
        ]);

        assert_eq!(
            fallback_models_in(&catalog, ProviderKind::Stt, "deepgram"),
            vec![
                ModelEntry {
                    id: "nova-3-general".into(),
                    label: "Nova 3".into()
                },
                ModelEntry {
                    id: "flux-general-en".into(),
                    label: "Flux".into()
                },
            ]
        );
        assert_eq!(
            fallback_models_in(&catalog, ProviderKind::Llm, "claude"),
            CLAUDE_SUBSCRIPTION_FALLBACK_MODELS
                .iter()
                .map(|id| ModelEntry {
                    id: (*id).into(),
                    label: (*id).into()
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn retired_models_stay_out_of_the_picker_even_when_preselected() {
        let mut retired = catalog_model(
            "deepgram/nova-3",
            "stt",
            "Nova 3",
            json!("nova-3-general"),
            true,
        );
        retired["retired"] = json!({ "since": "2026-12-01" });
        let catalog = deepgram_catalog(vec![
            catalog_model(
                "deepgram/flux",
                "stt",
                "Flux",
                json!("flux-general-en"),
                true,
            ),
            retired,
            catalog_model(
                "deepgram/flux-multi",
                "stt",
                "Flux Multilingual",
                json!("flux-general-multi"),
                true,
            ),
        ]);

        let ids: Vec<String> = fallback_models_in(&catalog, ProviderKind::Stt, "deepgram")
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(ids, ["flux-general-en", "flux-general-multi"]);
    }

    #[test]
    fn retiring_the_last_listed_model_does_not_restore_it_from_the_builtin_list() {
        let mut retired = catalog_model(
            "deepgram/nova-3",
            "stt",
            "Nova 3",
            json!("nova-3-general"),
            false,
        );
        retired["retired"] = json!({ "since": "2026-12-01" });
        let catalog = deepgram_catalog(vec![retired]);

        let ids: Vec<String> = fallback_models_in(&catalog, ProviderKind::Stt, "deepgram")
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            ids,
            ["flux-general-multi", "flux-general-en", "nova-3-medical"]
        );
    }

    #[tokio::test]
    async fn openrouter_lists_only_the_models_the_key_may_use_for_each_job() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models/user"))
            .and(wiremock::matchers::query_param(
                "output_modalities",
                "transcription",
            ))
            .and(header("authorization", "Bearer sk-or-v1-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {
                        "id": "openai/whisper-large-v3",
                        "name": "OpenAI: Whisper Large v3",
                        "endpoints": ["/api/v1/audio/transcriptions"]
                    },
                    {
                        "id": "openai/gpt-audio",
                        "name": "OpenAI: GPT Audio",
                        "endpoints": ["/api/v1/chat/completions"]
                    }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/models/user"))
            .and(header("authorization", "Bearer sk-or-v1-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {
                        "id": "anthropic/claude-sonnet-5",
                        "name": "Anthropic: Claude Sonnet 5",
                        "endpoints": ["/api/v1/chat/completions", "/api/v1/responses"]
                    },
                    {
                        "id": "openai/text-embedding-3-small",
                        "name": "OpenAI: Embedding",
                        "endpoints": ["/api/v1/embeddings"]
                    },
                    { "id": "z-ai/glm-5", "name": "Z.ai: GLM 5" }
                ]
            })))
            .mount(&server)
            .await;
        let base = format!("{}/api/v1", server.uri());
        let listed = |entries: Vec<ModelEntry>| {
            entries
                .into_iter()
                .map(|entry| (entry.id, entry.label))
                .collect::<Vec<_>>()
        };

        let intelligence =
            fetch_openrouter_models(ProviderKind::Llm, &base, Some("sk-or-v1-fixture"))
                .await
                .unwrap();
        assert_eq!(
            listed(intelligence),
            [
                (
                    "anthropic/claude-sonnet-5".to_owned(),
                    "Anthropic: Claude Sonnet 5".to_owned()
                ),
                ("z-ai/glm-5".to_owned(), "Z.ai: GLM 5".to_owned()),
            ]
        );
        let voice = fetch_openrouter_models(ProviderKind::Stt, &base, Some("sk-or-v1-fixture"))
            .await
            .unwrap();
        assert_eq!(
            listed(voice),
            [(
                "openai/whisper-large-v3".to_owned(),
                "OpenAI: Whisper Large v3".to_owned()
            )]
        );
        assert_eq!(
            fetch_openrouter_models(ProviderKind::Stt, &base, None).await,
            None
        );
    }

    #[tokio::test]
    async fn an_openrouter_key_allowed_no_models_lists_none_but_a_failed_listing_is_unknown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/empty/api/v1/models/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": [] })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/filtered/api/v1/models/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "openai/text-embedding-3-small", "endpoints": ["/api/v1/embeddings"] }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/denied/api/v1/models/user"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "data": [], "error": { "message": "sk-or-v1-fixture rejected" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/odd/api/v1/models/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .mount(&server)
            .await;
        let fetch = |prefix: &str| {
            let base = format!("{}/{prefix}/api/v1", server.uri());
            async move {
                fetch_openrouter_models(ProviderKind::Llm, &base, Some("sk-or-v1-fixture")).await
            }
        };

        assert_eq!(fetch("empty").await, Some(Vec::new()));
        assert_eq!(fetch("filtered").await, Some(Vec::new()));
        assert_eq!(fetch("denied").await, None);
        assert_eq!(fetch("odd").await, None);
    }

    #[tokio::test]
    async fn litellm_lists_the_keys_chat_aliases_for_intelligence_and_transcription_aliases_for_voice()
     {
        let server = MockServer::start().await;
        let models = serde_json::json!({
            "data": [
                { "id": "team-summary", "object": "model", "mode": "chat" },
                { "id": "team-embed", "object": "model", "mode": "embedding" },
                { "id": "team-transcribe", "object": "model", "mode": "audio_transcription" },
                { "id": "openai/*", "object": "model", "mode": "chat" },
                { "id": "legacy-alias", "object": "model" }
            ]
        });
        Mock::given(method("GET"))
            .and(path("/litellm/v1/models"))
            .and(header("authorization", "Bearer sk-virtual-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(models))
            .mount(&server)
            .await;
        let base = format!("{}/litellm/v1", server.uri());
        let ids = |entries: Vec<ModelEntry>| {
            entries
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };

        let chat = fetch_models(
            ProviderKind::Llm,
            "litellm",
            &base,
            Some("sk-virtual-fixture"),
            None,
        )
        .await;
        assert_eq!(ids(chat), ["team-summary", "legacy-alias"]);
        let voice = fetch_models(
            ProviderKind::Stt,
            "litellm",
            &base,
            Some("sk-virtual-fixture"),
            None,
        )
        .await;
        assert_eq!(ids(voice), ["team-transcribe"]);
        assert!(
            fetch_models(ProviderKind::Llm, "litellm", &base, None, None)
                .await
                .is_empty()
        );
    }
}
