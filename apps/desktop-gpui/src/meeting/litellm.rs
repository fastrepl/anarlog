use serde_json::{Value, json};

use super::config::ProviderKind;

pub const PROVIDER: &str = "litellm";
pub static KEY_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub const NEEDS_GATEWAY: &str = "Add your LiteLLM gateway in Settings → Intelligence.";
pub const KEY_FOR_OTHER_GATEWAY: &str = "The saved LiteLLM key belongs to a different gateway. Enter this gateway's virtual key in Settings → Intelligence.";
pub const UNREACHABLE: &str = "Couldn't reach the LiteLLM gateway. Check that it's running and that its URL in Settings → Intelligence is right.";

pub fn connection_kind(kind: ProviderKind, provider: &str) -> ProviderKind {
    if provider == PROVIDER {
        ProviderKind::Llm
    } else {
        kind
    }
}

pub fn endpoint(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    if !url.has_host() || !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix("/v1").unwrap_or(path);
    Some(format!("{}{path}", url.origin().ascii_serialization()))
}

pub fn bind_key(base_url: &str, key: &str) -> Option<String> {
    Some(json!({ "endpoint": endpoint(base_url)?, "key": key.trim() }).to_string())
}

pub fn key_for(stored: &str, base_url: &str) -> Result<Option<String>, &'static str> {
    if stored.trim().is_empty() {
        return Ok(None);
    }
    let bound: Value = serde_json::from_str(stored).map_err(|_| KEY_FOR_OTHER_GATEWAY)?;
    let key = bound["key"].as_str().ok_or(KEY_FOR_OTHER_GATEWAY)?;
    match endpoint(base_url) {
        Some(endpoint) if bound["endpoint"].as_str() == Some(endpoint.as_str()) => {
            Ok(Some(key.to_owned()).filter(|key| !key.is_empty()))
        }
        _ => Err(KEY_FOR_OTHER_GATEWAY),
    }
}

pub fn http_failure(status: u16, error_type: Option<&str>) -> String {
    match (status, error_type) {
        (_, Some("budget_exceeded")) => {
            "This LiteLLM key has used its budget. Ask your gateway admin to raise it.".into()
        }
        (400, _) => "LiteLLM rejected the request for this model (HTTP 400). Ask your gateway admin to check the model's setup, including its mode if it only supports the Responses API.".into(),
        (401, _) => "LiteLLM didn't accept the virtual key. Check it in Settings → Intelligence.".into(),
        (403, _) => "This LiteLLM key can't use the selected model. Pick a model listed for the key, or ask your gateway admin for access.".into(),
        (404, _) => "LiteLLM couldn't find this route or model. Check the gateway URL, including any path prefix, and the model name.".into(),
        (429, _) => "LiteLLM is rate limiting this key. Try again in a moment.".into(),
        (500..=599, _) => format!(
            "The LiteLLM gateway or its upstream provider failed (HTTP {status}). Try again, or check the gateway's logs."
        ),
        _ => format!("LiteLLM returned HTTP {status}."),
    }
}

pub fn error_type(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value["error"]["type"]
        .as_str()
        .filter(|kind| {
            kind.len() <= 64 && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_key_is_only_sent_to_the_gateway_it_was_saved_for() {
        let stored = bind_key("https://gw.example.com/litellm/v1", " sk-team ").unwrap();
        for same in [
            "https://gw.example.com/litellm/v1",
            "https://gw.example.com/litellm/v1/",
            "https://gw.example.com/litellm",
            "https://GW.example.com:443/litellm/",
        ] {
            assert_eq!(key_for(&stored, same), Ok(Some("sk-team".into())), "{same}");
        }
        for other in [
            "https://gw.example.com/v1",
            "https://gw.example.com/other/v1",
            "https://gw.example.com:8443/litellm/v1",
            "http://gw.example.com/litellm/v1",
            "https://gw.example.com.attacker.test/litellm/v1",
            "",
        ] {
            assert_eq!(
                key_for(&stored, other),
                Err(KEY_FOR_OTHER_GATEWAY),
                "{other}"
            );
        }
        assert_eq!(
            key_for("sk-unbound", "https://gw.example.com/litellm/v1"),
            Err(KEY_FOR_OTHER_GATEWAY)
        );
        assert_eq!(key_for("", "https://gw.example.com/v1"), Ok(None));
    }
}
