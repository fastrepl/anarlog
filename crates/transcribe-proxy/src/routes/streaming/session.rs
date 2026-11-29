use owhisper_client::{Auth, Provider};

use crate::config::SttProxyConfig;
use crate::provider_selector::SelectedProvider;
use crate::query_params::QueryParams;
use crate::routes::AppState;

use super::parse_param;

#[derive(serde::Deserialize)]
pub struct InitResponse {
    pub id: String,
    pub url: String,
}

pub fn session_init_url<'a>(
    config: &'a SttProxyConfig,
    selected: &SelectedProvider,
) -> Option<&'a str> {
    if !matches!(selected.provider().auth(), Auth::SessionInit { .. }) {
        return None;
    }

    if selected.upstream_url().is_some() {
        return None;
    }

    config
        .session_init_urls
        .get(&selected.provider())
        .map(String::as_str)
        .or_else(|| selected.provider().default_api_url())
}

pub fn build_session_config(
    provider: Provider,
    params: &QueryParams,
) -> Result<serde_json::Value, String> {
    let sample_rate: u32 = parse_param(params, "sample_rate", 16000);
    let channels: u8 = parse_param(params, "channels", 1);
    provider
        .session_init_config(sample_rate, channels)
        .ok_or_else(|| format!("{:?} does not support session init config", provider))
}

#[tracing::instrument(
    name = "stt.session.init",
    skip(state, selected, params),
    fields(
        anarlog.subsystem = "stt",
        anarlog.stt.provider.name = ?selected.provider()
    )
)]
pub async fn init_session(
    state: &AppState,
    selected: &SelectedProvider,
    header_name: &'static str,
    params: &QueryParams,
) -> Result<String, String> {
    let provider = selected.provider();
    let init_url = session_init_url(&state.config, selected)
        .ok_or_else(|| format!("{:?} does not support session init", provider))?;

    let config = build_session_config(provider, params)?;
    let timeout = state.config.connect_timeout;

    let init: InitResponse = tokio::time::timeout(timeout, async {
        let resp = anlg_observability::with_current_trace_context(
            state
                .client
                .post(init_url)
                .header(header_name, selected.api_key())
                .header("Content-Type", "application/json"),
        )
        .json(&config)
        .send()
        .await
        .map_err(|_| "session init request failed".to_string())?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(format!("session init failed: {status}"));
        }

        resp.json()
            .await
            .map_err(|_| "session init parse failed".to_string())
    })
    .await
    .map_err(|_| {
        tracing::warn!(
            error.type = "session_init_timeout",
            anarlog.stt.provider.name = ?provider,
            anarlog.timeout_ms = timeout.as_millis() as u64,
            "session_init_timeout"
        );
        "session init timed out".to_string()
    })??;

    tracing::debug!(
        anarlog.stt.provider.name = ?provider,
        "session_initialized"
    );

    Ok(init.url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> SttProxyConfig {
        let mut env = crate::Env::default();
        env.stt.gladia_api_key = Some("gladia-key".to_string());
        env.stt.deepgram_api_key = Some("deepgram-key".to_string());
        let supabase = anlg_api_env::SupabaseEnv {
            supabase_url: String::new(),
            supabase_anon_key: String::new(),
            supabase_service_role_key: String::new(),
        };
        SttProxyConfig::new(&env, &supabase)
    }

    #[test]
    fn session_init_url_preserves_upstream_overrides_and_supports_explicit_init_urls() {
        let default_config = test_config();
        let gladia = default_config
            .provider_selector()
            .select(Some(Provider::Gladia))
            .unwrap();
        assert_eq!(
            session_init_url(&default_config, &gladia),
            Provider::Gladia.default_api_url()
        );

        let custom_init_config =
            test_config().with_session_init_url(Provider::Gladia, "http://127.0.0.1:9000/v2/live");
        let gladia = custom_init_config
            .provider_selector()
            .select(Some(Provider::Gladia))
            .unwrap();
        assert_eq!(
            session_init_url(&custom_init_config, &gladia),
            Some("http://127.0.0.1:9000/v2/live")
        );

        for gateway_url in [
            "http://gateway.example.com",
            "https://gateway.example.com",
            "wss://gateway.example.com/v2/live",
        ] {
            let gateway_config = test_config()
                .with_upstream_url(Provider::Gladia, gateway_url)
                .with_session_init_url(Provider::Gladia, "http://127.0.0.1:9000/v2/live");
            let gladia = gateway_config
                .provider_selector()
                .select(Some(Provider::Gladia))
                .unwrap();
            assert_eq!(
                session_init_url(&gateway_config, &gladia),
                None,
                "upstream_url override {gateway_url} must bypass session init"
            );
        }

        let deepgram_config = test_config()
            .with_session_init_url(Provider::Deepgram, "http://127.0.0.1:9000/v1/listen");
        let deepgram = deepgram_config
            .provider_selector()
            .select(Some(Provider::Deepgram))
            .unwrap();
        assert_eq!(session_init_url(&deepgram_config, &deepgram), None);
    }
}
