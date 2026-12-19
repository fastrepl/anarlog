use serde_json::Value;

use super::config::ProviderKind;

pub const PROVIDER: &str = "litellm";
pub const KEY_ORIGIN: &str = "key_origin";
pub const SETTING: &str = "ai_provider:llm:litellm";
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

pub fn origin(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    url.has_host().then(|| url.origin().ascii_serialization())
}

pub fn key_matches(config: &Value, base_url: &str) -> bool {
    origin(base_url).is_some_and(|origin| config[KEY_ORIGIN].as_str() == Some(origin.as_str()))
}

pub fn http_failure(status: u16, error_type: Option<&str>) -> String {
    match (status, error_type) {
        (_, Some("budget_exceeded")) => {
            "This LiteLLM key has used its budget. Ask your gateway admin to raise it.".into()
        }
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_saved_key_is_only_sent_to_the_gateway_it_was_saved_for() {
        let config = json!({"base_url": "https://gw.example.com/litellm/v1", KEY_ORIGIN: "https://gw.example.com"});
        assert!(key_matches(&config, "https://gw.example.com/litellm/v1"));
        assert!(key_matches(&config, "https://gw.example.com/v1/"));
        assert!(!key_matches(&config, "https://gw.example.com:8443/v1"));
        assert!(!key_matches(&config, "http://gw.example.com/v1"));
        assert!(!key_matches(
            &config,
            "https://gw.example.com.attacker.test/v1"
        ));
        assert!(!key_matches(&json!({}), "https://gw.example.com/v1"));
    }
}
