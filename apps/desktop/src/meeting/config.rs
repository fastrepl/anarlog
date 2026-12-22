use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anlg_listener_core::{
    TranscriptionMode,
    actors::{SessionParams, resolve_transcription_mode},
};
use anlg_listener2_core::{BatchParams, BatchProvider};
use desktop_runtime::{Result, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::{
    capture::{CaptureConfig, StartResolver},
    model::{Retention, failure},
    recovery::RecoveryResolver,
};
use crate::product::settings;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Stt,
    Llm,
}

impl ProviderKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Stt => "stt",
            Self::Llm => "llm",
        }
    }
}

pub(crate) const SIGN_IN_FOR_AI: &str = "Sign in to use Anarlog AI";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Provider,
    SignIn,
    Plan,
    ApiKey,
    Model,
    DeviceModel,
    DeviceRecordings,
}

impl Setup {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Provider => "Transcription isn't set up. Choose a provider in Settings.",
            Self::SignIn => {
                "Anarlog transcription needs you to sign in. Sign in, or choose another provider in Settings."
            }
            Self::Plan => {
                "Anarlog transcription needs an active plan or trial. Choose on-device transcription or your own API key in Settings."
            }
            Self::ApiKey => "Your transcription provider needs an API key. Add it in Settings.",
            Self::Model => {
                "Your on-device transcription model isn't downloaded yet. Download it in Settings."
            }
            Self::DeviceModel => crate::device_only::NO_TRANSCRIPTION_MODEL,
            Self::DeviceRecordings => crate::device_only::RECORDINGS_OFF,
        }
    }

    pub fn saved_audio_message(self, cx: &gpui::App) -> String {
        crate::i18n::tf(
            "{0} The audio is saved, so you can transcribe it after the meeting.",
            &[("0", crate::i18n::t(self.message(), cx))],
            cx,
        )
    }

    pub fn of(error: &ServiceError) -> Option<Self> {
        let ServiceError::Failed(message) = error else {
            return None;
        };
        [
            Self::Provider,
            Self::SignIn,
            Self::Plan,
            Self::ApiKey,
            Self::Model,
            Self::DeviceModel,
            Self::DeviceRecordings,
        ]
        .into_iter()
        .find(|setup| setup.message() == message.as_ref())
    }
}

impl From<Setup> for ServiceError {
    fn from(setup: Setup) -> Self {
        failure(setup.message())
    }
}

pub struct CloudAccess {
    pub access_token: String,
    pub user_id: String,
    pub is_paid: bool,
}

pub struct LocalRequest {
    pub model: String,
    pub file: Option<PathBuf>,
    pub batch: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnDeviceStatus {
    pub soniqo_available: bool,
    pub apple_speech_available: bool,
    pub installed_stt_models: std::collections::BTreeSet<String>,
    pub stt_downloads: std::collections::BTreeMap<String, anlg_model_downloader::DownloadStatus>,
    pub apple_foundation_unavailable: Option<String>,
}

pub type OnDeviceResolver = Arc<dyn Fn() -> BoxFuture<'static, OnDeviceStatus> + Send + Sync>;

pub type CloudResolver = Arc<dyn Fn() -> BoxFuture<'static, Result<CloudAccess>> + Send + Sync>;
pub type LocalResolver =
    Arc<dyn Fn(LocalRequest) -> BoxFuture<'static, Result<String>> + Send + Sync>;
pub type SecretResolver =
    Arc<dyn Fn(ProviderKind, String) -> BoxFuture<'static, Result<Option<String>>> + Send + Sync>;

#[derive(Clone)]
pub struct ProviderServices {
    pub runtime: RuntimeHandle,
    pub api_url: String,
    pub cloud: CloudResolver,
    pub local: LocalResolver,
    pub on_device: OnDeviceResolver,
    pub secret: SecretResolver,
    pub secret_write: super::subscription::SecretWriter,
    pub subscription_coordinator: super::subscription::CredentialCoordinator,
    pub antigravity: Option<desktop_antigravity::Antigravity>,
}

#[derive(Default)]
pub struct Connection {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub self_human_id: Option<String>,
}

pub struct Preferences {
    values: settings::Snapshot,
    providers: BTreeMap<String, Value>,
    legacy: Value,
}

impl Preferences {
    pub fn value(&self, key: &str) -> &Value {
        self.values.get(key).map_or(&Value::Null, |v| &v.value)
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().trim().into()
    }

    pub fn managed(&self, key: &str) -> bool {
        self.values
            .get(key)
            .is_some_and(|setting| setting.source == "Managed")
    }

    pub fn strings(&self, key: &str) -> Result<Vec<String>> {
        let value = self.value(key);
        match value {
            Value::String(text) if text.is_empty() => Ok(Vec::new()),
            Value::String(text) => serde_json::from_str(text).map_err(failure),
            Value::Array(_) => serde_json::from_value(value.clone()).map_err(failure),
            _ => Ok(Vec::new()),
        }
    }

    pub fn languages(&self) -> Result<Vec<anlg_language::Language>> {
        let mut languages: Vec<anlg_language::Language> = Vec::new();
        for value in [self.text("ai_language")]
            .into_iter()
            .chain(self.strings("spoken_languages")?)
        {
            if let Ok(language) = value.parse::<anlg_language::Language>()
                && !languages
                    .iter()
                    .any(|seen| seen.iso639() == language.iso639())
            {
                languages.push(language);
            }
        }
        Ok(languages)
    }

    pub(crate) fn provider(&self, kind: ProviderKind, provider: &str) -> &Value {
        self.providers
            .get(&format!("ai_provider:{}:{provider}", kind.key()))
            .unwrap_or(&self.legacy["ai"][kind.key()][provider])
    }
}

pub async fn preferences(runtime: &RuntimeHandle) -> Result<Preferences> {
    runtime.submit(|services| async move {
        let rows = services.executor.execute(
            format!("SELECT id, CASE WHEN length(CAST(value_json AS BLOB)) <= 524288 THEN value_json END AS value_json, length(CAST(value_json AS BLOB)) > 524288 AS oversized, 0 AS source_rank FROM app_settings WHERE id NOT LIKE 'capture_%' AND id NOT LIKE 'gpui_%' AND id NOT LIKE 'session_audio_retention_exempt:%' UNION ALL SELECT id, CASE WHEN length(CAST(value_json AS BLOB)) <= 524288 THEN value_json END, length(CAST(value_json AS BLOB)) > 524288, 1 FROM synced_preferences WHERE {} UNION ALL SELECT id, NULL, 0, 2 FROM managed_app_settings", settings::OWN_SYNCED_PREFERENCES),
            vec![],
        ).await.map_err(failure)?;
        let values = settings::decode(&rows)?;
        let mut providers = BTreeMap::new();
        let mut legacy = Value::Null;
        for row in &rows {
            let id = row["id"].as_str().unwrap_or_default();
            if row["source_rank"] != 0 || (!id.starts_with("ai_provider:") && id != "legacy_settings_document") { continue; }
            let value = serde_json::from_str(row["value_json"].as_str().unwrap_or("null")).map_err(failure)?;
            if id == "legacy_settings_document" { legacy = value; } else { providers.insert(id.into(), value); }
        }
        Ok(Preferences { values, providers, legacy })
    })?.receive().await
}

impl ProviderServices {
    pub fn ai_services(
        &self,
        capture_active: super::ai::CaptureActivity,
    ) -> Result<super::ai_view::AiViewServices> {
        let approvals = super::tools::Approvals::default();
        Ok(super::ai_view::AiViewServices {
            ai: Arc::new(super::ai::AiServices::new(
                self.runtime.clone(),
                self.ai_resolver(),
                super::tools::executor(
                    self.runtime.clone(),
                    approvals.clone(),
                    Some(super::tools::WebAccess {
                        api_url: self.api_url.clone(),
                        cloud: self.cloud.clone(),
                    }),
                ),
                capture_active,
            )?),
            context: super::context::resolver(self.runtime.clone()),
            approvals,
        })
    }

    pub fn start_resolver(&self) -> StartResolver {
        let services = self.clone();
        Arc::new(move |session| {
            let services = services.clone();
            Box::pin(async move { services.capture(session).await })
        })
    }

    pub fn recovery_resolver(&self) -> RecoveryResolver {
        let services = self.clone();
        Arc::new(move |session, path| {
            let services = services.clone();
            Box::pin(async move { services.batch(session, path).await })
        })
    }

    pub async fn connection(
        &self,
        preferences: &Preferences,
        kind: ProviderKind,
        batch: bool,
    ) -> Result<Connection> {
        let provider = preferences.text(&format!("current_{}_provider", kind.key()));
        let mut model = preferences.text(&format!("current_{}_model", kind.key()));
        if matches!(kind, ProviderKind::Stt) {
            model = crate::product::provider_catalog::stt_model(&provider, &model).into();
        }
        if provider.is_empty() || model.is_empty() && !anlg_http::is_device_only() {
            return Err(match kind {
                ProviderKind::Stt => Setup::Provider.into(),
                ProviderKind::Llm => failure(NO_PROVIDER),
            });
        }
        if !anlg_http::is_device_only() {
            return self
                .connect(preferences, kind, provider, model, batch)
                .await;
        }
        if !crate::device_only::is_installed(kind, &model) {
            return Err(crate::device_only::missing(kind));
        }
        self.connect(preferences, kind, provider, model, batch)
            .await
            .map_err(|error| {
                if matches!(error, ServiceError::Cancelled) {
                    return error;
                }
                tracing::warn!(%error, "an installed model could not be started");
                crate::device_only::missing(kind)
            })
    }

    async fn connect(
        &self,
        preferences: &Preferences,
        kind: ProviderKind,
        provider: String,
        model: String,
        batch: bool,
    ) -> Result<Connection> {
        let stt = matches!(kind, ProviderKind::Stt);
        let config_kind = super::litellm::connection_kind(kind, &provider);
        let config = preferences.provider(config_kind, &provider);
        let mut connection = Connection {
            provider,
            model,
            base_url: String::new(),
            api_key: String::new(),
            self_human_id: None,
        };
        let local = stt && is_local(&connection.provider, &connection.model)
            || !stt && connection.provider == "local";
        if local {
            let file = if connection.model == "local-file" {
                let path = preferences.text("local_stt_model_path");
                if path.is_empty() {
                    return Err(failure(NO_LOCAL_MODEL_FILE));
                }
                Some(PathBuf::from(path))
            } else {
                None
            };
            connection.base_url = (self.local)(LocalRequest {
                model: connection.model.clone(),
                file,
                batch,
            })
            .await
            .map_err(|error| match &error {
                ServiceError::Failed(message)
                    if stt
                        && message.as_ref()
                            == crate::product::local::models::MODEL_NOT_DOWNLOADED =>
                {
                    Setup::Model.into()
                }
                _ => error,
            })?;
            if connection.base_url.is_empty() {
                return Err(failure("The local model did not return a ready endpoint."));
            }
            if matches!(kind, ProviderKind::Llm) {
                connection.provider = "custom".into();
            }
            return Ok(connection);
        }
        if connection.provider == "anarlog" || connection.provider == "hyprnote" {
            let access = (self.cloud)().await.map_err(|error| match &error {
                ServiceError::Failed(message) if stt && message.as_ref() == SIGN_IN_FOR_AI => {
                    Setup::SignIn.into()
                }
                _ => error,
            })?;
            if access.access_token.is_empty() {
                return Err(if stt {
                    Setup::SignIn.into()
                } else {
                    failure(SIGNED_OUT_CLOUD)
                });
            }
            if !access.is_paid {
                return Err(if stt {
                    Setup::Plan.into()
                } else {
                    failure(PLAN_LAPSED)
                });
            }
            connection.base_url = format!("{}/{}", self.api_url.trim_end_matches('/'), kind.key());
            connection.api_key = access.access_token;
            connection.self_human_id = Some(access.user_id);
            connection.provider = "anarlog".into();
        } else if connection.provider == super::openrouter::PROVIDER {
            let llm_row = preferences.provider(ProviderKind::Llm, &connection.provider);
            let stt_row = preferences.provider(ProviderKind::Stt, &connection.provider);
            connection.base_url = super::openrouter::base(kind, llm_row, stt_row);
            connection.api_key =
                super::openrouter::key(kind, llm_row, stt_row, &self.secret).await?;
            if connection.api_key.is_empty() {
                return Err(if stt {
                    Setup::ApiKey.into()
                } else {
                    failure(MISSING_API_KEY)
                });
            }
        } else {
            connection.base_url = config["base_url"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .into();
            if connection.base_url.is_empty() && connection.provider == super::litellm::PROVIDER {
                return Err(failure(super::litellm::NEEDS_GATEWAY));
            }
            if connection.base_url.is_empty() {
                connection.base_url = match kind {
                    ProviderKind::Stt => stt_base(&connection.provider),
                    ProviderKind::Llm => super::provider::default_base(&connection.provider),
                }
                .ok_or_else(|| failure(MISSING_BASE_URL))?;
            }
            let key_optional = match kind {
                ProviderKind::Stt => matches!(
                    connection.provider.as_str(),
                    "nvidia" | "custom" | super::litellm::PROVIDER
                ),
                ProviderKind::Llm => matches!(
                    connection.provider.as_str(),
                    "ollama"
                        | "lmstudio"
                        | "custom"
                        | "apple_foundation"
                        | super::litellm::PROVIDER
                ),
            };
            let stored = match (self.secret)(config_kind, connection.provider.clone()).await {
                Ok(stored) => stored,
                Err(_)
                    if key_optional
                        && reqwest::Url::parse(&connection.base_url).is_ok_and(|url| {
                            crate::product::providers::is_private_network_url(&url)
                        }) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            connection.api_key = if connection.provider == super::litellm::PROVIDER {
                super::litellm::key_for(stored.as_deref().unwrap_or_default(), &connection.base_url)
                    .map_err(failure)?
                    .unwrap_or_default()
            } else {
                stored
                    .unwrap_or_else(|| config["api_key"].as_str().unwrap_or_default().into())
                    .trim()
                    .into()
            };
            if connection.api_key.is_empty() && !key_optional {
                return Err(if stt {
                    Setup::ApiKey.into()
                } else {
                    failure(MISSING_API_KEY)
                });
            }
        }
        if connection.provider == "scaleway"
            && !owhisper_client::ScalewayAdapter::is_valid_base(&connection.base_url)
        {
            return Err(failure("Use the HTTPS endpoint at api.scaleway.ai."));
        }
        let url = reqwest::Url::parse(&connection.base_url)
            .map_err(|_| failure("Invalid provider URL."))?;
        let has_api_key = !connection.api_key.trim().is_empty();
        let allow_http = crate::product::providers::is_private_network_url(&url) || !has_api_key;
        if (url.scheme() != "https" && !(allow_http && url.scheme() == "http"))
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(failure(
                "Provider URL must use HTTPS, or HTTP on a local network, without embedded credentials.",
            ));
        }
        Ok(connection)
    }

    pub async fn capture(&self, session: SessionId) -> Result<CaptureConfig> {
        let preferences = preferences(&self.runtime).await?;
        if crate::device_only::recordings_off(&preferences.values) {
            return Err(Setup::DeviceRecordings.into());
        }
        let retention = Retention::from_setting(preferences.value("audio_retention"))?;
        let (connection, setup, substituted) = match self
            .connection(&preferences, ProviderKind::Stt, false)
            .await
        {
            Ok(connection) => (connection, None, None),
            Err(error) => {
                let Some(setup) = Setup::of(&error) else {
                    return Err(error);
                };
                match self.ready_on_device(&preferences, false).await {
                    Some(connection) => (connection, None, Some(setup)),
                    None if retention != Retention::Never => {
                        (Connection::default(), Some(setup), None)
                    }
                    None => return Err(error),
                }
            }
        };
        let (memo, participants, mut keywords) = self.session_hints(session.clone()).await?;
        let self_human_id = self
            .runtime
            .submit(|services| async move { super::speaker::load_self_identity(&services).await })?
            .receive()
            .await?
            .human_id
            .or(connection.self_human_id);
        keywords.extend(preferences.strings("personalization_dictionary_terms")?);
        normalize_keywords(&mut keywords);
        let languages = transcription_languages(
            &connection.provider,
            &connection.model,
            &preferences.languages()?,
        );
        if connection.provider == "nvidia" && languages.len() > 1 {
            return Err(ServiceError::Unsupported(NVIDIA_ONE_LANGUAGE.into()));
        }
        let mut base_url = connection.base_url;
        if matches!(connection.provider.as_str(), "nvidia" | "zoom_scribe")
            && let Ok(mut parsed) = reqwest::Url::parse(&base_url)
            && !parsed.query_pairs().any(|(key, _)| key == "provider")
        {
            parsed
                .query_pairs_mut()
                .append_pair("provider", &connection.provider);
            base_url = parsed.into();
        }
        let mut params = SessionParams {
            session_id: session.0.to_string(),
            retain_audio: Some(retention != Retention::Never),
            languages,
            onboarding: false,
            transcription_mode: if setup.is_some()
                || connection.provider == "local_file"
                || connection.provider == super::litellm::PROVIDER
                || connection.model == "local-file"
            {
                TranscriptionMode::Batch
            } else {
                TranscriptionMode::Live
            },
            model: connection.model,
            base_url,
            api_key: connection.api_key,
            keywords,
            mic_device: Some(preferences.text("microphone_device")).filter(|s| !s.is_empty()),
            participant_human_ids: participants,
            self_human_id,
            speaker_assignments: Vec::new(),
            capture_started_at_ms: None,
            preserve_existing_archive: false,
        };
        params.transcription_mode = params.effective_transcription_mode();
        Ok(CaptureConfig {
            params,
            provider: connection.provider,
            retention,
            memo,
            recovery: setup.is_none().then(|| self.recovery_resolver()),
            setup,
            substituted,
        })
    }

    pub(crate) async fn ready_on_device(
        &self,
        preferences: &Preferences,
        batch: bool,
    ) -> Option<Connection> {
        if crate::device_only::is_enforced() {
            return None;
        }
        let installed = (self.on_device)().await.installed_stt_models;
        let live_only = !batch
            && Retention::from_setting(preferences.value("audio_retention"))
                .is_ok_and(|retention| retention == Retention::Never);
        for provider in crate::product::provider_catalog::STT {
            for model in crate::product::provider_catalog::stt_models(provider.id) {
                let soniqo = model
                    .parse::<anlg_transcribe_soniqo::SoniqoModel>()
                    .ok()
                    .filter(|_| provider.id == "soniqo")
                    .map(|soniqo| if batch { soniqo.batch_model() } else { soniqo });
                let model = soniqo.map_or(*model, |soniqo| soniqo.as_str());
                if !is_local(provider.id, model) || !installed.contains(model) {
                    continue;
                }
                if let Some(soniqo) = soniqo
                    && !preferences
                        .languages()
                        .is_ok_and(|languages| soniqo.supports_languages(&languages))
                {
                    continue;
                }
                if provider.id == "local_file" {
                    if live_only {
                        continue;
                    }
                    if let Ok(anlg_local_model::LocalModel::Whisper(whisper)) =
                        crate::product::local::models::ModelService::resolve(model)
                    {
                        let supported = whisper.supported_languages();
                        if !preferences.languages().is_ok_and(|languages| {
                            languages.iter().all(|language| {
                                supported
                                    .iter()
                                    .any(|whisper| whisper.iso639() == language.iso639())
                            })
                        }) {
                            continue;
                        }
                    }
                }
                if provider.id == "apple_speech" {
                    let Ok(languages) = preferences.languages() else {
                        continue;
                    };
                    let downloaded = tokio::task::spawn_blocking(move || {
                        anlg_transcribe_speechanalyzer::preferred_locales().is_ok_and(|preferred| {
                            apple_speech_ready(&preferred, &languages, batch, |locale| {
                                anlg_transcribe_speechanalyzer::is_model_downloaded(locale)
                                    .unwrap_or(false)
                            })
                        })
                    })
                    .await
                    .unwrap_or(false);
                    if !downloaded {
                        continue;
                    }
                }
                if let Ok(connection) = self
                    .connect(
                        preferences,
                        ProviderKind::Stt,
                        provider.id.into(),
                        model.into(),
                        batch,
                    )
                    .await
                {
                    if live_only
                        && preferences.languages().is_ok_and(|languages| {
                            resolve_transcription_mode(
                                if connection.provider == "local_file"
                                    || connection.model == "local-file"
                                {
                                    TranscriptionMode::Batch
                                } else {
                                    TranscriptionMode::Live
                                },
                                &connection.base_url,
                                &connection.model,
                                &languages,
                            ) == TranscriptionMode::Batch
                        })
                    {
                        continue;
                    }
                    return Some(connection);
                }
            }
        }
        None
    }

    pub async fn batch(&self, session: SessionId, path: PathBuf) -> Result<BatchParams> {
        let preferences = preferences(&self.runtime).await?;
        let connection = match self.connection(&preferences, ProviderKind::Stt, true).await {
            Err(error) if Setup::of(&error).is_some() => self
                .ready_on_device(&preferences, true)
                .await
                .ok_or(error)?,
            connection => connection?,
        };
        let (_, _, mut keywords) = self.session_hints(session.clone()).await?;
        keywords.extend(preferences.strings("personalization_dictionary_terms")?);
        normalize_keywords(&mut keywords);
        let provider = batch_provider(&connection.provider, &connection.model)?;
        let languages = transcription_languages(
            &connection.provider,
            &connection.model,
            &preferences.languages()?,
        );
        if let Some(adapter) = provider.to_adapter_kind()
            && !adapter.is_supported_languages_batch(&languages, Some(&connection.model))
        {
            return Err(failure(
                "Selected batch model does not support the meeting languages.",
            ));
        }
        Ok(BatchParams {
            session_id: session.0.to_string(),
            provider,
            file_path: path
                .to_str()
                .ok_or_else(|| failure("Audio path is not valid UTF-8."))?
                .into(),
            model: Some(connection.model),
            base_url: connection.base_url,
            api_key: connection.api_key,
            languages,
            keywords,
            num_speakers: None,
            min_speakers: None,
            max_speakers: None,
            known_speakers: Vec::new(),
        })
    }

    pub(crate) async fn session_hints(
        &self,
        session: SessionId,
    ) -> Result<(String, Vec<String>, Vec<String>)> {
        self.runtime.submit(move |services| async move {
            let rows = services.executor.execute(
                "SELECT s.title, COALESCE(d.body, '') AS memo, COALESCE(d.body_format, 'prosemirror_json') AS body_format FROM sessions s LEFT JOIN session_documents d ON d.session_id = s.id AND d.kind = 'note' AND d.deleted_at IS NULL WHERE s.id = ? AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?))) LIMIT 1".into(),
                vec![json!(session), super::access::param()],
            ).await.map_err(failure)?;
            let row = rows.first().ok_or_else(|| failure("Meeting is missing or locked."))?;
            let memo = super::context::markdown(row["memo"].as_str().unwrap_or_default(), row["body_format"].as_str().unwrap_or_default())?;
            let mut keywords = vec![row["title"].as_str().unwrap_or_default().into()];
            let participants = services.executor.execute(
                "SELECT p.human_id, COALESCE(NULLIF(h.name, ''), p.display_name) AS name FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL WHERE p.session_id = ? AND p.source <> 'excluded' AND p.deleted_at IS NULL ORDER BY p.id LIMIT 500".into(), vec![json!(session)]
            ).await.map_err(failure)?;
            let mut ids = Vec::new();
            for participant in participants {
                if let Some(id) = participant["human_id"].as_str().filter(|id| !id.is_empty()) { ids.push(id.into()); }
                if let Some(name) = participant["name"].as_str() { keywords.push(name.into()); }
            }
            Ok((memo, ids, keywords))
        })?.receive().await
    }
}

pub(crate) fn transcription_languages(
    provider: &str,
    model: &str,
    languages: &[anlg_language::Language],
) -> Vec<anlg_language::Language> {
    if provider == "zoom_scribe" {
        owhisper_client::ZoomScribeAdapter::transcription_languages(Some(model), languages)
    } else {
        languages.to_vec()
    }
}

pub(crate) const NO_PROVIDER: &str = "Choose a provider and model in settings.";
pub(crate) const NO_LOCAL_MODEL_FILE: &str = "Choose a local transcription model file.";
pub(crate) const SIGNED_OUT_CLOUD: &str = "Sign in to use Anarlog AI.";
pub(crate) const PLAN_LAPSED: &str = "Anarlog AI requires an active paid plan or trial.";
pub(crate) const MISSING_BASE_URL: &str = "Configure this provider's base URL.";
pub(crate) const MISSING_API_KEY: &str = "Save this provider's API key in secure settings.";
pub(crate) const NVIDIA_ONE_LANGUAGE: &str =
    "NVIDIA Speech NIM live transcription supports at most one spoken language.";
pub(crate) const NEEDS_SAVED_AUDIO: &str = "This provider needs saved audio for batch transcription. Choose a live provider for Don’t save.";

pub(crate) fn normalize_keywords(values: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    values.retain_mut(|value| {
        *value = value.trim().to_owned();
        !value.is_empty() && value.len() <= 256 && seen.insert(value.to_lowercase())
    });
    values.truncate(50);
}

pub(crate) fn is_local(provider: &str, model: &str) -> bool {
    matches!(
        provider,
        "local_file" | "soniqo" | "apple_speech" | "apple-speech"
    ) || (matches!(provider, "anarlog" | "hyprnote")
        && (model.starts_with("soniqo-")
            || model.starts_with("am-")
            || model == "apple-speech"
            || model == "local-file"))
}

pub(super) fn apple_speech_ready(
    preferred: &[String],
    languages: &[anlg_language::Language],
    batch: bool,
    downloaded: impl Fn(&str) -> bool,
) -> bool {
    let locale = |languages: &[anlg_language::Language]| {
        anlg_transcribe_speechanalyzer::session_locale(preferred, languages)
            .is_some_and(|locale| downloaded(&locale))
    };
    if batch && !languages.is_empty() {
        return languages
            .iter()
            .all(|language| locale(std::slice::from_ref(language)));
    }
    locale(languages)
}

pub(crate) fn batch_provider(provider: &str, model: &str) -> Result<BatchProvider> {
    if provider == super::litellm::PROVIDER {
        return Ok(BatchProvider::LiteLlm);
    }
    if provider == "local_file" || model == "local-file" {
        return Ok(BatchProvider::WhisperLocal);
    }
    if is_local(provider, model) {
        return Ok(if model.starts_with("soniqo-") {
            BatchProvider::Soniqo
        } else if model == "apple-speech" {
            BatchProvider::AppleSpeech
        } else {
            BatchProvider::Am
        });
    }
    match provider {
        "custom" | "cloudflare_workers_ai" => Ok(BatchProvider::Deepgram),
        "hyprnote" => Ok(BatchProvider::Anarlog),
        provider => provider.parse().map_err(failure),
    }
}

fn stt_base(provider: &str) -> Option<String> {
    let base = match provider {
        "zoom_scribe" => "https://api.zoom.us/v2/aiservices/scribe",
        "assemblyai" => "https://api.assemblyai.com",
        "gladia" => "https://api.gladia.io",
        "openrouter" => "https://openrouter.ai/api/v1",
        "siliconflow" => "https://api.siliconflow.com/v1",
        "scaleway" => owhisper_client::ScalewayAdapter::API_BASE,
        "zai" => "https://api.z.ai/api/paas/v4",
        "wisprflow" => "https://platform-api.wisprflow.ai",
        "azure_speech" | "aws_transcribe" | "cloudflare_workers_ai" | "custom" => return None,
        value => {
            return value
                .parse::<owhisper_client::Provider>()
                .ok()
                .map(|p| p.default_api_base().into());
        }
    };
    Some(base.into())
}

pub const PROVIDER_KEYS: &str = "ai-provider-api-keys";

pub fn keyring_secrets(identifier: String) -> SecretResolver {
    store_secrets(anlg_desktop_identity::SecureStore::keyring(&identifier))
}

pub fn store_secrets<F, S>(store: anlg_desktop_identity::SecureStore<F>) -> SecretResolver
where
    F: Fn(&str, &str) -> keyring::Result<S> + Send + Sync + 'static,
    S: anlg_desktop_identity::SecretSlot,
{
    let store = Arc::new(store);
    Arc::new(move |kind, provider| {
        let store = store.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                store
                    .read(PROVIDER_KEYS, &format!("{}:{provider}", kind.key()))
                    .map_err(failure)
            })
            .await
            .map_err(failure)?
        })
    })
}
