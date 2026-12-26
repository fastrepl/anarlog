mod batch;
mod callback;
pub mod error;
mod language;
mod live;
mod words;

use super::LanguageSupport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, strum::EnumString, strum::AsRefStr)]
pub enum SonioxModel {
    #[default]
    #[strum(
        serialize = "stt-v6",
        serialize = "stt-rt-v6",
        serialize = "stt-async-v6",
        serialize = "stt-v5",
        serialize = "stt-rt-v5",
        serialize = "stt-async-v5",
        serialize = "stt-v4",
        serialize = "stt-rt-v4",
        serialize = "stt-async-v4",
        serialize = "stt-v3",
        serialize = "stt-rt-v3",
        serialize = "stt-async-v3",
        serialize = "stt-rt-v3-preview",
        serialize = "stt-rt-preview-v2",
        serialize = "stt-async-preview-v1",
        serialize = "stt-async-preview"
    )]
    V6,
}

impl SonioxModel {
    pub fn live_model(&self) -> &'static str {
        "stt-rt-v6"
    }

    pub fn batch_model(&self) -> &'static str {
        "stt-async-v6"
    }
}

#[derive(Clone, Default)]
pub struct SonioxAdapter;

impl SonioxAdapter {
    pub fn resolve_model(model: Option<&str>) -> SonioxModel {
        match model {
            Some(m) if crate::providers::is_meta_model(m) => SonioxModel::default(),
            Some(m) => m.parse::<SonioxModel>().unwrap_or_default(),
            None => SonioxModel::default(),
        }
    }

    pub fn language_support_live(languages: &[anlg_language::Language]) -> LanguageSupport {
        LanguageSupport::min(languages.iter().map(language::single_language_support))
    }

    pub fn language_support_batch(languages: &[anlg_language::Language]) -> LanguageSupport {
        Self::language_support_live(languages)
    }

    pub fn is_supported_languages_live(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_live(languages).is_supported()
    }

    pub fn is_supported_languages_batch(languages: &[anlg_language::Language]) -> bool {
        Self::language_support_batch(languages).is_supported()
    }

    pub(crate) fn api_host(api_base: &str) -> String {
        use crate::providers::Provider;

        let default_host = Provider::Soniox.default_api_host();

        if api_base.is_empty() {
            return default_host.to_string();
        }

        let url: url::Url = api_base.parse().expect("invalid_api_base");
        url.host_str().unwrap_or(default_host).to_string()
    }

    pub(crate) fn ws_host(api_base: &str) -> String {
        use crate::providers::Provider;

        let api_host = Self::api_host(api_base);
        let domain = api_host
            .strip_prefix("api.")
            .or_else(|| api_host.strip_prefix("stt-rt."))
            .or_else(|| Provider::Soniox.is_host(&api_host).then_some(&*api_host));

        match domain {
            Some(domain) => format!("stt-rt.{domain}"),
            None => Provider::Soniox.default_ws_host().to_string(),
        }
    }

    pub(crate) fn build_ws_url_from_base(api_base: &str) -> (url::Url, Vec<(String, String)>) {
        use crate::providers::Provider;

        super::build_ws_url_from_base_with(Provider::Soniox, api_base, |_parsed| {
            format!(
                "wss://{}{}",
                Self::ws_host(api_base),
                Provider::Soniox.ws_path()
            )
            .parse()
            .expect("invalid_ws_url")
        })
    }
}

pub(super) fn documented_language_codes() -> &'static [&'static str] {
    language::SUPPORTED_LANGUAGES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v6_uses_async_v6_for_batch_and_rt_v6_for_live() {
        let model = SonioxAdapter::resolve_model(Some("stt-v6"));

        assert_eq!(model.batch_model(), "stt-async-v6");
        assert_eq!(model.live_model(), "stt-rt-v6");
    }

    #[test]
    fn explicit_v6_models_resolve_to_v6() {
        let async_model = SonioxAdapter::resolve_model(Some("stt-async-v6"));
        let live_model = SonioxAdapter::resolve_model(Some("stt-rt-v6"));

        assert_eq!(async_model, SonioxModel::V6);
        assert_eq!(async_model.batch_model(), "stt-async-v6");
        assert_eq!(live_model, SonioxModel::V6);
        assert_eq!(live_model.live_model(), "stt-rt-v6");
    }

    #[test]
    fn meta_models_resolve_to_latest_soniox_model() {
        assert_eq!(SonioxAdapter::resolve_model(Some("cloud")), SonioxModel::V6);
        assert_eq!(SonioxAdapter::resolve_model(Some("auto")), SonioxModel::V6);
        assert_eq!(SonioxAdapter::resolve_model(None), SonioxModel::V6);
    }

    #[test]
    fn legacy_versions_are_sent_as_v6() {
        for legacy in [
            "stt-v5",
            "stt-rt-v5",
            "stt-async-v5",
            "stt-v3",
            "stt-rt-v3",
            "stt-async-v4",
            "stt-rt-v4",
            "stt-async-preview",
        ] {
            let model = SonioxAdapter::resolve_model(Some(legacy));
            assert_eq!(model, SonioxModel::V6, "{legacy}");
            assert_eq!(model.live_model(), "stt-rt-v6", "{legacy}");
            assert_eq!(model.batch_model(), "stt-async-v6", "{legacy}");
        }
    }

    #[test]
    fn test_build_ws_url_from_base() {
        let cases = [
            ("", "wss://stt-rt.soniox.com/transcribe-websocket", vec![]),
            (
                "https://api.soniox.com",
                "wss://stt-rt.soniox.com/transcribe-websocket",
                vec![],
            ),
            (
                "https://soniox.com",
                "wss://stt-rt.soniox.com/transcribe-websocket",
                vec![],
            ),
            (
                "https://stt-rt.eu.soniox.com",
                "wss://stt-rt.eu.soniox.com/transcribe-websocket",
                vec![],
            ),
            (
                "https://api.anarlog.so?provider=soniox",
                "wss://api.anarlog.so/listen",
                vec![("provider", "soniox")],
            ),
            (
                "https://api.anarlog.so/listen?provider=soniox",
                "wss://api.anarlog.so/listen",
                vec![("provider", "soniox")],
            ),
            (
                "http://localhost:8787/listen?provider=soniox",
                "ws://localhost:8787/listen",
                vec![("provider", "soniox")],
            ),
        ];

        for (input, expected_url, expected_params) in cases {
            let (url, params) = SonioxAdapter::build_ws_url_from_base(input);
            assert_eq!(url.as_str(), expected_url, "input: {}", input);
            assert_eq!(
                params,
                expected_params
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>(),
                "input: {}",
                input
            );
        }
    }
}
