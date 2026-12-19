use std::sync::atomic::AtomicU64;

use desktop_runtime::Result;
use serde_json::Value;

use super::config::{ProviderKind, SecretResolver};
use super::model::failure;

pub const PROVIDER: &str = "openrouter";
pub const DEFAULT_BASE: &str = "https://openrouter.ai/api/v1";
pub const SHARED: &str = "shared_with_intelligence";
pub static KEY_REVISION: AtomicU64 = AtomicU64::new(0);
pub const NOT_OFFICIAL: &str = "Voice shares the Intelligence OpenRouter key only with openrouter.ai, eu.openrouter.ai or us.openrouter.ai. Enter a separate key for Voice in Settings → Voice.";

const ENDPOINTS: [&str; 3] = [
    DEFAULT_BASE,
    "https://eu.openrouter.ai/api/v1",
    "https://us.openrouter.ai/api/v1",
];

pub fn official_endpoint(base: &str) -> Option<&'static str> {
    let base = base.trim();
    if base.is_empty() {
        return Some(DEFAULT_BASE);
    }
    let url = reqwest::Url::parse(base).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let normalized = format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str()?,
        url.path().trim_end_matches('/')
    );
    ENDPOINTS
        .into_iter()
        .find(|endpoint| *endpoint == normalized)
}

pub fn row_base(row: &Value) -> &str {
    row["base_url"].as_str().unwrap_or_default().trim()
}

pub fn shares_intelligence(stt: &Value) -> bool {
    stt[SHARED].as_bool() == Some(true)
}

pub fn same_endpoint(left: &str, right: &str) -> bool {
    official_endpoint(left).is_some_and(|endpoint| official_endpoint(right) == Some(endpoint))
}

fn source(kind: ProviderKind, stt: &Value) -> ProviderKind {
    if kind == ProviderKind::Stt && shares_intelligence(stt) {
        ProviderKind::Llm
    } else {
        kind
    }
}

pub fn base(kind: ProviderKind, llm: &Value, stt: &Value) -> String {
    let row = match source(kind, stt) {
        ProviderKind::Llm => llm,
        ProviderKind::Stt => stt,
    };
    match row_base(row) {
        "" => DEFAULT_BASE.to_owned(),
        base => base.to_owned(),
    }
}

pub fn inline_key<'a>(kind: ProviderKind, llm: &'a Value, stt: &'a Value) -> &'a str {
    let source = source(kind, stt);
    if source != kind && official_endpoint(row_base(llm)).is_none() {
        return "";
    }
    let row = match source {
        ProviderKind::Llm => llm,
        ProviderKind::Stt => stt,
    };
    row["api_key"].as_str().unwrap_or_default().trim()
}

pub async fn key(
    kind: ProviderKind,
    llm: &Value,
    stt: &Value,
    secret: &SecretResolver,
) -> Result<String> {
    let source = source(kind, stt);
    if source != kind && official_endpoint(row_base(llm)).is_none() {
        return Err(failure(NOT_OFFICIAL));
    }
    let inline = inline_key(kind, llm, stt).to_owned();
    Ok(secret(source, PROVIDER.to_owned())
        .await?
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .unwrap_or(inline))
}

pub fn http_failure(status: u16) -> String {
    owhisper_client::OpenRouterAdapter::failure_message(status).to_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use serde_json::json;

    use super::*;

    fn keyring(entries: &[(ProviderKind, &str)]) -> SecretResolver {
        let store: Arc<Mutex<HashMap<&'static str, String>>> = Arc::new(Mutex::new(
            entries
                .iter()
                .map(|(kind, key)| (kind.key(), (*key).to_owned()))
                .collect(),
        ));
        Arc::new(move |kind, provider| {
            assert_eq!(provider, PROVIDER);
            let value = store.lock().unwrap().get(kind.key()).cloned();
            Box::pin(async move { Ok(value) })
        })
    }

    fn resolve(
        kind: ProviderKind,
        llm: &Value,
        stt: &Value,
        secret: &SecretResolver,
    ) -> std::result::Result<(String, String), String> {
        futures::executor::block_on(key(kind, llm, stt, secret))
            .map(|key| (base(kind, llm, stt), key))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn only_the_documented_openrouter_endpoints_are_official() {
        for (url, endpoint) in [
            ("", DEFAULT_BASE),
            ("https://openrouter.ai/api/v1", DEFAULT_BASE),
            ("https://OpenRouter.ai:443/api/v1/", DEFAULT_BASE),
            (
                "https://eu.openrouter.ai/api/v1",
                "https://eu.openrouter.ai/api/v1",
            ),
            (
                "https://us.openrouter.ai/api/v1/",
                "https://us.openrouter.ai/api/v1",
            ),
        ] {
            assert_eq!(official_endpoint(url), Some(endpoint), "{url}");
        }
        for url in [
            "http://openrouter.ai/api/v1",
            "https://openrouter.ai/api/v2",
            "https://openrouter.ai/proxy/api/v1",
            "https://openrouter.ai/api/v1?region=eu",
            "https://gateway.openrouter.ai/api/v1",
            "https://openrouter.ai.example.com/api/v1",
            "https://evilopenrouter.ai/api/v1",
            "https://user:pass@openrouter.ai/api/v1",
            "https://openrouter.ai:8443/api/v1",
            "https://proxy.example.com/openrouter/v1",
        ] {
            assert_eq!(official_endpoint(url), None, "{url}");
        }
    }

    #[test]
    fn a_separate_voice_key_and_region_stay_with_voice() {
        let secret = keyring(&[
            (ProviderKind::Llm, "sk-or-intelligence"),
            (ProviderKind::Stt, "sk-or-voice"),
        ]);
        let global = json!({"base_url": DEFAULT_BASE});
        let eu = json!({"base_url": "https://eu.openrouter.ai/api/v1"});
        for (llm, stt) in [(&global, &eu), (&eu, &global)] {
            assert_eq!(
                resolve(ProviderKind::Llm, llm, stt, &secret),
                Ok((row_base(llm).into(), "sk-or-intelligence".into()))
            );
            assert_eq!(
                resolve(ProviderKind::Stt, llm, stt, &secret),
                Ok((row_base(stt).into(), "sk-or-voice".into()))
            );
        }
    }

    #[test]
    fn a_removed_key_never_falls_back_to_the_other_tab() {
        let intelligence_only = keyring(&[(ProviderKind::Llm, "sk-or-intelligence")]);
        let voice_only = keyring(&[(ProviderKind::Stt, "sk-or-voice")]);
        let llm = json!({"base_url": DEFAULT_BASE});
        let separate = json!({"base_url": "https://eu.openrouter.ai/api/v1"});
        assert_eq!(
            resolve(ProviderKind::Stt, &llm, &separate, &intelligence_only),
            Ok(("https://eu.openrouter.ai/api/v1".into(), String::new()))
        );
        assert_eq!(
            resolve(ProviderKind::Llm, &llm, &separate, &voice_only),
            Ok((DEFAULT_BASE.into(), String::new()))
        );
        let shared = json!({"base_url": "", SHARED: true});
        assert_eq!(
            resolve(ProviderKind::Stt, &llm, &shared, &voice_only),
            Ok((DEFAULT_BASE.into(), String::new()))
        );
    }

    #[test]
    fn a_settings_key_counts_for_voice_only_through_an_official_shared_endpoint() {
        let llm = json!({"base_url": "https://eu.openrouter.ai/api/v1", "api_key": "sk-or-inline"});
        let proxy = json!({"base_url": "https://proxy.example.com/v1", "api_key": "sk-or-inline"});
        let shared = json!({SHARED: true});
        let separate = json!({"api_key": " sk-or-voice "});
        assert_eq!(inline_key(ProviderKind::Stt, &llm, &shared), "sk-or-inline");
        assert_eq!(inline_key(ProviderKind::Stt, &proxy, &shared), "");
        assert_eq!(
            inline_key(ProviderKind::Stt, &llm, &separate),
            "sk-or-voice"
        );
        assert_eq!(
            inline_key(ProviderKind::Llm, &proxy, &separate),
            "sk-or-inline"
        );
    }

    #[test]
    fn a_shared_voice_row_uses_the_intelligence_key_only_at_an_official_endpoint() {
        let secret = keyring(&[
            (ProviderKind::Llm, "sk-or-intelligence"),
            (ProviderKind::Stt, "sk-or-old-voice"),
        ]);
        let shared = json!({"base_url": "https://proxy.example.com/v1", SHARED: true});
        let eu = json!({"base_url": "https://eu.openrouter.ai/api/v1"});
        assert_eq!(
            resolve(ProviderKind::Stt, &eu, &shared, &secret),
            Ok((
                "https://eu.openrouter.ai/api/v1".into(),
                "sk-or-intelligence".into()
            ))
        );
        for custom in [
            "https://proxy.example.com/v1",
            "https://openrouter.ai.example.com/api/v1",
            "http://openrouter.ai/api/v1",
        ] {
            let llm = json!({"base_url": custom});
            assert_eq!(
                resolve(ProviderKind::Stt, &llm, &shared, &secret),
                Err(NOT_OFFICIAL.into()),
                "{custom}"
            );
            assert_eq!(
                resolve(ProviderKind::Llm, &llm, &shared, &secret),
                Ok((custom.into(), "sk-or-intelligence".into()))
            );
        }
    }
}
