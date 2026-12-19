use std::sync::atomic::{AtomicU64, Ordering};

use desktop_runtime::Result;
use serde_json::Value;

use super::config::{ProviderKind, SecretResolver};
use super::subscription::SecretWriter;

pub const PROVIDER: &str = "openrouter";
pub const DEFAULT_BASE: &str = "https://openrouter.ai/api/v1";
pub static KEY_REVISION: AtomicU64 = AtomicU64::new(0);

pub fn is_openrouter_url(base: &str) -> bool {
    reqwest::Url::parse(base.trim()).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.host_str().is_some_and(|host| {
                let host = host.trim_end_matches('.').to_ascii_lowercase();
                host == "openrouter.ai" || host.ends_with(".openrouter.ai")
            })
    })
}

fn row_base(row: &Value) -> &str {
    row["base_url"].as_str().unwrap_or_default().trim()
}

fn row_key(row: &Value) -> &str {
    row["api_key"].as_str().unwrap_or_default().trim()
}

fn official_or_unset(base: &str) -> bool {
    base.is_empty() || is_openrouter_url(base)
}

pub fn shared(llm: &Value, stt: &Value) -> bool {
    official_or_unset(row_base(llm)) && official_or_unset(row_base(stt))
}

fn rows<'a>(kind: ProviderKind, llm: &'a Value, stt: &'a Value) -> (&'a Value, &'a Value) {
    match kind {
        ProviderKind::Llm => (llm, stt),
        ProviderKind::Stt => (stt, llm),
    }
}

fn other(kind: ProviderKind) -> ProviderKind {
    match kind {
        ProviderKind::Llm => ProviderKind::Stt,
        ProviderKind::Stt => ProviderKind::Llm,
    }
}

pub fn shares_with(kind: ProviderKind, llm: &Value, stt: &Value, base: &str) -> bool {
    official_or_unset(base.trim()) && official_or_unset(row_base(rows(kind, llm, stt).1))
}

pub fn base(kind: ProviderKind, llm: &Value, stt: &Value) -> String {
    let candidates = if shared(llm, stt) {
        [row_base(llm), row_base(stt)]
    } else {
        [row_base(rows(kind, llm, stt).0), ""]
    };
    candidates
        .into_iter()
        .find(|base| !base.is_empty())
        .unwrap_or(DEFAULT_BASE)
        .to_owned()
}

pub async fn key(
    kind: ProviderKind,
    llm: &Value,
    stt: &Value,
    secret: &SecretResolver,
) -> Result<String> {
    let (own, other_row) = rows(kind, llm, stt);
    let read = |kind: ProviderKind, row: &Value| {
        let inline = row_key(row).to_owned();
        let pending = secret(kind, PROVIDER.to_owned());
        async move {
            Ok::<_, desktop_runtime::ServiceError>(
                pending
                    .await?
                    .map(|key| key.trim().to_owned())
                    .filter(|key| !key.is_empty())
                    .unwrap_or(inline),
            )
        }
    };
    let key = read(kind, own).await?;
    if !key.is_empty() || !shared(llm, stt) {
        return Ok(key);
    }
    read(other(kind), other_row).await
}

pub async fn save_key(
    writer: &SecretWriter,
    kind: ProviderKind,
    llm: &Value,
    stt: &Value,
    base: &str,
    secret: String,
) -> Result<()> {
    if !shares_with(kind, llm, stt, base) {
        writer(kind, PROVIDER.to_owned(), secret).await?;
    } else {
        writer(ProviderKind::Llm, PROVIDER.to_owned(), secret).await?;
        if kind == ProviderKind::Stt {
            writer(ProviderKind::Stt, PROVIDER.to_owned(), String::new()).await?;
        }
    }
    KEY_REVISION.fetch_add(1, Ordering::Relaxed);
    Ok(())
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

    type Keyring = Arc<Mutex<HashMap<(&'static str, String), String>>>;

    fn keyring(entries: &[(ProviderKind, &str)]) -> (Keyring, SecretResolver, SecretWriter) {
        let store: Keyring = Arc::new(Mutex::new(
            entries
                .iter()
                .map(|(kind, key)| ((kind.key(), PROVIDER.to_owned()), (*key).to_owned()))
                .collect(),
        ));
        let read = store.clone();
        let write = store.clone();
        let resolver: SecretResolver = Arc::new(move |kind, provider| {
            let value = read.lock().unwrap().get(&(kind.key(), provider)).cloned();
            Box::pin(async move { Ok(value) })
        });
        let writer: SecretWriter = Arc::new(move |kind, provider, value| {
            let mut map = write.lock().unwrap();
            if value.is_empty() {
                map.remove(&(kind.key(), provider));
            } else {
                map.insert((kind.key(), provider), value);
            }
            Box::pin(async { Ok(()) })
        });
        (store, resolver, writer)
    }

    fn resolve(
        kind: ProviderKind,
        llm: &Value,
        stt: &Value,
        secret: &SecretResolver,
    ) -> (String, String) {
        (
            base(kind, llm, stt),
            futures::executor::block_on(key(kind, llm, stt, secret)).unwrap(),
        )
    }

    #[test]
    fn only_https_openrouter_hosts_count_as_openrouter() {
        for url in [
            "https://openrouter.ai/api/v1",
            "https://eu.openrouter.ai/api/v1",
            "https://us.openrouter.ai/api/v1/",
        ] {
            assert!(is_openrouter_url(url), "{url}");
        }
        for url in [
            "http://openrouter.ai/api/v1",
            "https://openrouter.ai.example.com/api/v1",
            "https://evilopenrouter.ai/api/v1",
            "https://user:pass@openrouter.ai/api/v1",
            "https://openrouter.ai:8443/api/v1",
            "https://proxy.example.com/openrouter/v1",
            "",
        ] {
            assert!(!is_openrouter_url(url), "{url}");
        }
    }

    #[test]
    fn one_key_and_region_serve_intelligence_and_voice() {
        let (_, secret, _) = keyring(&[(ProviderKind::Llm, "sk-or-fixture")]);
        let llm = json!({"base_url": "https://eu.openrouter.ai/api/v1", "api_key": ""});
        let stt = json!({"base_url": "https://openrouter.ai/api/v1", "api_key": ""});
        for kind in [ProviderKind::Llm, ProviderKind::Stt] {
            assert_eq!(
                resolve(kind, &llm, &stt, &secret),
                (
                    "https://eu.openrouter.ai/api/v1".into(),
                    "sk-or-fixture".into()
                )
            );
        }
        let (_, voice_only, _) = keyring(&[(ProviderKind::Stt, "sk-or-voice")]);
        assert_eq!(
            resolve(ProviderKind::Llm, &Value::Null, &Value::Null, &voice_only),
            (DEFAULT_BASE.into(), "sk-or-voice".into())
        );
    }

    #[test]
    fn a_separate_voice_key_keeps_its_billing_until_replaced_from_voice() {
        let (store, secret, writer) = keyring(&[
            (ProviderKind::Llm, "sk-or-intelligence"),
            (ProviderKind::Stt, "sk-or-voice"),
        ]);
        let row = json!({"base_url": DEFAULT_BASE});
        assert_eq!(
            resolve(ProviderKind::Stt, &row, &row, &secret).1,
            "sk-or-voice"
        );

        futures::executor::block_on(save_key(
            &writer,
            ProviderKind::Llm,
            &row,
            &row,
            DEFAULT_BASE,
            "sk-or-new".into(),
        ))
        .unwrap();
        assert_eq!(
            resolve(ProviderKind::Llm, &row, &row, &secret).1,
            "sk-or-new"
        );
        assert_eq!(
            resolve(ProviderKind::Stt, &row, &row, &secret).1,
            "sk-or-voice"
        );

        futures::executor::block_on(save_key(
            &writer,
            ProviderKind::Stt,
            &row,
            &row,
            DEFAULT_BASE,
            "sk-or-both".into(),
        ))
        .unwrap();
        assert_eq!(
            resolve(ProviderKind::Llm, &row, &row, &secret).1,
            "sk-or-both"
        );
        assert_eq!(
            resolve(ProviderKind::Stt, &row, &row, &secret).1,
            "sk-or-both"
        );
        assert!(
            !store
                .lock()
                .unwrap()
                .contains_key(&("stt", PROVIDER.to_owned()))
        );
    }

    #[test]
    fn a_key_is_never_shared_with_a_custom_host() {
        let (store, secret, writer) = keyring(&[(ProviderKind::Llm, "sk-or-fixture")]);
        let llm = json!({"base_url": DEFAULT_BASE});
        let proxy = json!({"base_url": "https://proxy.example.com/v1"});
        assert_eq!(
            resolve(ProviderKind::Stt, &llm, &proxy, &secret),
            ("https://proxy.example.com/v1".into(), String::new())
        );
        assert_eq!(
            resolve(ProviderKind::Llm, &llm, &proxy, &secret),
            (DEFAULT_BASE.into(), "sk-or-fixture".into())
        );

        futures::executor::block_on(save_key(
            &writer,
            ProviderKind::Stt,
            &llm,
            &proxy,
            "https://proxy.example.com/v1",
            "sk-proxy".into(),
        ))
        .unwrap();
        let store = store.lock().unwrap();
        assert_eq!(store[&("llm", PROVIDER.to_owned())], "sk-or-fixture");
        assert_eq!(store[&("stt", PROVIDER.to_owned())], "sk-proxy");
    }
}
