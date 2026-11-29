use owhisper_client::{Auth, Provider};

use crate::provider_selector::SelectedProvider;
use crate::query_params::QueryParams;
use crate::routes::AppState;

use super::parse_param;

#[derive(serde::Deserialize)]
pub struct InitResponse {
    pub id: String,
    pub url: String,
}

pub fn session_init_url(selected: &SelectedProvider) -> Option<&str> {
    if !matches!(selected.provider().auth(), Auth::SessionInit { .. }) {
        return None;
    }

    match selected.upstream_url() {
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => Some(url),
        Some(_) => None,
        None => selected.provider().default_api_url(),
    }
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
    let init_url = session_init_url(selected)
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
