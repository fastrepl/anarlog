use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anlg_local_model::LocalModel;
use anlg_model_downloader::{DownloadStatus, ModelDownloadManager, ModelDownloaderRuntime};
use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::future::BoxFuture;
use tokio::process::Child;

use super::failure;

pub struct EngineResources {
    pub argmax: PathBuf,
    pub llama_server: PathBuf,
    pub argmax_api_key: String,
}

pub const UNAVAILABLE_ON_PLATFORM: &str = "Unavailable on this platform";
pub const NOT_IN_BUILD: &str = "Not available in this build";
pub(crate) const MODEL_NOT_DOWNLOADED: &str =
    "Download the model with Add model before starting it";
pub(crate) const NEEDS_APPLE_SILICON: &str =
    "This model requires Apple Silicon; choose a cloud transcription provider on this platform";

pub const LLAMA_CONTEXT: usize = 16384;
const LLAMA_START_POLLS: usize = 240;

struct DownloadRuntime {
    directory: PathBuf,
    progress: Mutex<HashMap<LocalModel, DownloadStatus>>,
}

impl ModelDownloaderRuntime<LocalModel> for DownloadRuntime {
    fn models_base(&self) -> std::result::Result<PathBuf, anlg_model_downloader::Error> {
        Ok(self.directory.clone())
    }
    fn emit_progress(&self, model: &LocalModel, status: DownloadStatus) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.insert(model.clone(), status);
        }
    }
}

pub struct ModelService {
    downloader: ModelDownloadManager<LocalModel>,
    runtime: Arc<DownloadRuntime>,
    resources: EngineResources,
    running: tokio::sync::Mutex<[Option<RunningModel>; 2]>,
    language_server: tokio::sync::Mutex<Option<LanguageServer>>,
    whisper: super::whisper::Engine,
    capture_active: Arc<dyn Fn() -> bool + Send + Sync>,
    meeting_languages: MeetingLanguages,
}

type MeetingLanguages =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Vec<anlg_language::Language>>> + Send + Sync>;

struct RunningModel {
    model: LocalModel,
    url: String,
    child: Child,
    _own: anlg_http::OwnServer,
}

struct LanguageServer {
    path: PathBuf,
    url: String,
    child: Child,
    _own: anlg_http::OwnServer,
}

#[derive(Clone, Debug)]
pub struct ModelState {
    pub model: LocalModel,
    pub installed: bool,
    pub running: bool,
    pub in_use: bool,
    pub progress: Option<DownloadStatus>,
    pub unavailable: Option<&'static str>,
}

impl ModelService {
    pub fn new(directory: PathBuf, resources: EngineResources) -> Self {
        let runtime = Arc::new(DownloadRuntime {
            directory,
            progress: Mutex::new(HashMap::new()),
        });
        Self {
            downloader: ModelDownloadManager::new(runtime.clone()),
            runtime,
            resources,
            running: tokio::sync::Mutex::new([None, None]),
            language_server: Default::default(),
            whisper: super::whisper::Engine::default(),
            capture_active: Arc::new(|| false),
            meeting_languages: Arc::new(|| Box::pin(async { Ok(Vec::new()) })),
        }
    }

    pub fn with_capture_active(
        mut self,
        capture_active: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.capture_active = capture_active;
        self
    }

    pub fn with_meeting_languages(mut self, meeting_languages: MeetingLanguages) -> Self {
        self.meeting_languages = meeting_languages;
        self
    }

    async fn with_apple_speech_locale<T: Send + 'static>(
        &self,
        work: impl FnOnce(&str) -> anlg_transcribe_speechanalyzer::Result<T> + Send + 'static,
    ) -> Result<anlg_transcribe_speechanalyzer::Result<T>> {
        let languages = (self.meeting_languages)().await?;
        tokio::task::spawn_blocking(move || {
            let preferred = anlg_transcribe_speechanalyzer::preferred_locales()?;
            work(&apple_speech_locale(&preferred, &languages)?)
        })
        .await
        .map_err(failure)
    }

    pub fn is_in_process_busy(&self, model: &LocalModel) -> bool {
        matches!(
            model,
            LocalModel::Soniqo(_) | LocalModel::AppleSpeech(_) | LocalModel::Whisper(_)
        ) && (self.capture_active)()
    }

    pub fn registry() -> Vec<LocalModel> {
        anlg_local_stt_core::SUPPORTED_MODELS
            .iter()
            .cloned()
            .chain(super::whisper::MODELS.map(LocalModel::Whisper))
            .chain(
                anlg_local_llm_core::SUPPORTED_MODELS
                    .iter()
                    .cloned()
                    .map(LocalModel::GgufLlm),
            )
            .collect()
    }

    pub fn is_language_model(id: &str) -> bool {
        Self::registry()
            .iter()
            .any(|model| matches!(model, LocalModel::GgufLlm(_)) && model.cli_name() == id)
    }

    pub fn active_downloads(&self) -> Vec<(String, u8)> {
        let mut downloads = self
            .runtime
            .progress
            .lock()
            .map(|progress| {
                progress
                    .iter()
                    .filter_map(|(model, status)| match status {
                        DownloadStatus::Downloading(percent) => {
                            Some((model.display_name(), *percent))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        downloads.sort();
        downloads
    }

    pub fn resolve(key: &str) -> Result<LocalModel> {
        Self::registry()
            .into_iter()
            .find(|m| m.cli_name() == key)
            .ok_or_else(|| failure("Unknown or unsupported model"))
    }

    pub fn unavailable(&self, model: &LocalModel) -> Option<&'static str> {
        if let LocalModel::Whisper(_) = model {
            return super::whisper::unavailable();
        }
        if !model.is_available_on_current_platform() {
            return Some(UNAVAILABLE_ON_PLATFORM);
        }
        let engine = match model {
            LocalModel::Am(_) => &self.resources.argmax,
            LocalModel::GgufLlm(_) => &self.resources.llama_server,
            _ => return None,
        };
        (!engine.is_file()).then_some(NOT_IN_BUILD)
    }

    fn ensure_available(&self, model: &LocalModel) -> Result<()> {
        if let (LocalModel::Whisper(_), Some(reason)) = (model, self.unavailable(model)) {
            return Err(failure(format!(
                "On-device Whisper can't run on this computer: {reason} Choose a cloud transcription provider instead"
            )));
        }
        match self.unavailable(model) {
            Some(UNAVAILABLE_ON_PLATFORM) => Err(failure(NEEDS_APPLE_SILICON)),
            Some(_) => Err(failure(format!(
                "{} is not available in this build of Anarlog; choose another model or provider",
                model.display_name()
            ))),
            None => Ok(()),
        }
    }

    pub async fn state(&self, model: LocalModel) -> Result<ModelState> {
        let unavailable = self.unavailable(&model);
        if unavailable == Some(UNAVAILABLE_ON_PLATFORM) {
            return Ok(ModelState {
                model,
                installed: false,
                running: false,
                in_use: false,
                progress: None,
                unavailable,
            });
        }
        let mut native_progress = None;
        let installed = match model.clone() {
            LocalModel::Soniqo(native) if model.is_available_on_current_platform() => {
                let state = tokio::task::spawn_blocking(move || {
                    anlg_transcribe_soniqo::model_download_state(native)
                })
                .await
                .map_err(failure)?
                .map_err(failure)?;
                native_progress =
                    download_status(&state.status, state.progress_percent, state.error);
                state.status == "ready"
            }
            LocalModel::AppleSpeech(_) if model.is_available_on_current_platform() => {
                match self
                    .with_apple_speech_locale(anlg_transcribe_speechanalyzer::model_download_state)
                    .await?
                {
                    Ok(state) => {
                        native_progress =
                            download_status(&state.status, state.progress_percent, state.error);
                        state.status == "ready"
                    }
                    Err(
                        error @ anlg_transcribe_speechanalyzer::Error::NoSupportedSystemLanguage,
                    ) => {
                        native_progress = Some(DownloadStatus::Failed(error.to_string()));
                        false
                    }
                    Err(error) => return Err(failure(error)),
                }
            }
            _ => self
                .downloader
                .is_downloaded(&model)
                .await
                .map_err(failure)?,
        };
        let mut running = self.running.lock().await;
        let running = &mut running[model_slot(&model)];
        if let Some(current) = running.as_mut()
            && current.child.try_wait().map_err(failure)?.is_some()
        {
            *running = None;
        }
        Ok(ModelState {
            running: running.as_ref().is_some_and(|r| r.model == model),
            in_use: self.is_in_process_busy(&model),
            progress: native_progress.or(self
                .runtime
                .progress
                .lock()
                .map_err(|_| failure("Model state lock poisoned"))?
                .get(&model)
                .cloned()),
            model,
            installed,
            unavailable,
        })
    }

    pub async fn download(&self, model: LocalModel) -> Result<()> {
        self.ensure_available(&model)?;
        match model {
            LocalModel::Soniqo(native) => tokio::task::spawn_blocking(move || {
                anlg_transcribe_soniqo::start_model_download(native)
            })
            .await
            .map_err(failure)?
            .map_err(failure),
            LocalModel::AppleSpeech(_) => self
                .with_apple_speech_locale(anlg_transcribe_speechanalyzer::start_model_download)
                .await?
                .map_err(failure),
            _ => self.downloader.download(&model).await.map_err(failure),
        }
    }

    pub async fn cancel(&self, model: LocalModel) -> Result<()> {
        if self.is_in_process_busy(&model) {
            return Err(failure(
                "Finish the active recording before changing or resetting this model",
            ));
        }
        match model {
            LocalModel::Soniqo(native) => {
                tokio::task::spawn_blocking(move || anlg_transcribe_soniqo::reset_model(native))
                    .await
                    .map_err(failure)?
                    .map_err(failure)
            }
            LocalModel::AppleSpeech(_) => self
                .with_apple_speech_locale(anlg_transcribe_speechanalyzer::release_locale)
                .await?
                .map_err(failure),
            _ => self
                .downloader
                .cancel_download(&model)
                .await
                .map(|_| ())
                .map_err(failure),
        }
    }

    pub async fn delete(&self, model: LocalModel) -> Result<()> {
        if self.is_in_process_busy(&model) {
            return Err(failure(
                "Finish the active recording before deleting this model",
            ));
        }
        if self.running.lock().await[model_slot(&model)]
            .as_ref()
            .is_some_and(|r| r.model == model)
        {
            return Err(failure("Stop this model before deleting it"));
        }
        self.cancel(model.clone()).await?;
        match model {
            LocalModel::Soniqo(native) => {
                tokio::task::spawn_blocking(move || anlg_transcribe_soniqo::delete_model(native))
                    .await
                    .map_err(failure)?
                    .map_err(failure)
            }
            LocalModel::AppleSpeech(_) => Ok(()),
            _ => self.downloader.delete(&model).await.map_err(failure),
        }
    }

    pub async fn batch(&self, model: LocalModel, cancel: CancellationToken) -> Result<String> {
        match &model {
            LocalModel::Soniqo(_) => {
                self.ensure_available(&model)?;
                if !self.state(model).await?.installed {
                    return Err(failure(MODEL_NOT_DOWNLOADED));
                }
                Ok(anlg_transcribe_soniqo::LOCAL_BASE_URL.into())
            }
            LocalModel::AppleSpeech(_) => {
                self.ensure_available(&model)?;
                if !self.state(model).await?.installed {
                    return Err(failure(MODEL_NOT_DOWNLOADED));
                }
                Ok(anlg_transcribe_speechanalyzer::LOCAL_BASE_URL.into())
            }
            _ => self.start(model, cancel).await,
        }
    }

    pub async fn start(&self, model: LocalModel, cancel: CancellationToken) -> Result<String> {
        self.ensure_available(&model)?;
        if !self.state(model.clone()).await?.installed {
            return Err(failure(MODEL_NOT_DOWNLOADED));
        }
        let mut running = self.running.lock().await;
        let running = &mut running[model_slot(&model)];
        match &model {
            LocalModel::Soniqo(_) => {
                stop_running(running).await?;
                return Ok(anlg_transcribe_soniqo::LOCAL_BASE_URL.into());
            }
            LocalModel::AppleSpeech(_) => {
                stop_running(running).await?;
                return Ok(anlg_transcribe_speechanalyzer::LOCAL_BASE_URL.into());
            }
            LocalModel::Whisper(_) => {
                stop_running(running).await?;
                return self
                    .whisper
                    .start(&model.install_path(&self.runtime.directory))
                    .await;
            }
            _ => {}
        }
        if let Some(current) = running.as_ref() {
            if current.model == model {
                return Ok(current.url.clone());
            }
            return Err(failure("Stop the active model before starting another"));
        }
        let (url, child, own) = match &model {
            LocalModel::Soniqo(_) | LocalModel::AppleSpeech(_) | LocalModel::Whisper(_) => {
                unreachable!("in-process engines return before child startup")
            }
            LocalModel::Am(am) => {
                if self.resources.argmax_api_key.is_empty() {
                    return Err(failure("Argmax engine credential is missing"));
                }
                let port = free_port()?;
                let mut child = crate::platform::process::async_command(&self.resources.argmax)
                    .args(["--port", &port.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(failure)?;
                let url = format!("http://127.0.0.1:{port}/v1");
                let own = anlg_http::own_server((std::net::Ipv4Addr::LOCALHOST, port).into());
                let client = anlg_am::Client::with_client(
                    anlg_http::client_builder_for(&url)
                        .no_proxy()
                        .build()
                        .map_err(failure)?,
                    &url,
                );
                let mut ready = false;
                for _ in 0..40 {
                    if cancel.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if child.try_wait().map_err(failure)?.is_some() {
                        return Err(failure("Argmax engine exited during startup"));
                    }
                    if let Ok(response) = client
                        .init(
                            anlg_am::InitRequest::new(self.resources.argmax_api_key.clone())
                                .with_model(am.clone(), self.runtime.directory.join("stt")),
                        )
                        .await
                        && response.is_success()
                    {
                        ready = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                if !ready {
                    return Err(failure("Argmax engine did not become ready"));
                }
                (url, child, own)
            }
            LocalModel::GgufLlm(_) => {
                self.spawn_llama(&model.install_path(&self.runtime.directory), &[], &cancel)
                    .await?
            }
        };
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        *running = Some(RunningModel {
            model,
            url: url.clone(),
            child,
            _own: own,
        });
        Ok(url)
    }

    async fn spawn_llama(
        &self,
        path: &std::path::Path,
        extra_args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<(String, Child, anlg_http::OwnServer)> {
        let port = free_port()?;
        let mut command = crate::platform::process::async_command(&self.resources.llama_server);
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("LLAMA_")
            {
                command.env_remove(name);
            }
        }
        let mut child = command
            .arg("--model")
            .arg(path)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--ctx-size", &LLAMA_CONTEXT.to_string(), "--parallel", "1"])
            .args(["--offline", "--no-ui", "--no-slots"])
            .args(["--cors-origins", "localhost", "--reasoning", "off"])
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failure)?;
        let base = format!("http://127.0.0.1:{port}");
        let own = anlg_http::own_server((std::net::Ipv4Addr::LOCALHOST, port).into());
        let client = anlg_http::client_builder_for(&base)
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()
            .map_err(failure)?;
        for _ in 0..LLAMA_START_POLLS {
            if cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            let healthy = client
                .get(format!("{base}/health"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
            if child.try_wait().map_err(failure)?.is_some() {
                return Err(failure("LLM engine exited during startup"));
            }
            if healthy {
                return Ok((format!("{base}/v1"), child, own));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(failure("LLM engine did not become ready"))
    }

    pub async fn start_language_model(
        &self,
        path: PathBuf,
        cancel: CancellationToken,
    ) -> Result<String> {
        let mut server = self.language_server.lock().await;
        if let Some(current) = server.as_mut()
            && current.path == path
            && current.child.try_wait().map_err(failure)?.is_none()
        {
            return Ok(current.url.clone());
        }
        *server = None;
        let (url, child, own) = self
            .spawn_llama(&path, &["--cache-ram", "0"], &cancel)
            .await?;
        *server = Some(LanguageServer {
            path,
            url: url.clone(),
            child,
            _own: own,
        });
        Ok(url)
    }

    pub async fn start_file(&self, path: &std::path::Path) -> Result<String> {
        self.whisper.start(path).await
    }

    pub async fn stop(&self) -> Result<()> {
        let mut errors = Vec::new();
        if let Some(mut server) = self.language_server.lock().await.take()
            && let Err(error) = server.child.kill().await
        {
            errors.push(error.to_string());
        }
        let mut running = self.running.lock().await;
        for current in running.iter_mut() {
            if let Err(error) = stop_running(current).await {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(failure(errors.join("; ")))
        }
    }

    pub async fn stop_kind(&self, model: &LocalModel) -> Result<()> {
        stop_running(&mut self.running.lock().await[model_slot(model)]).await
    }
}

pub(crate) fn apple_speech_locale(
    preferred: &[String],
    meeting_languages: &[anlg_language::Language],
) -> anlg_transcribe_speechanalyzer::Result<String> {
    anlg_transcribe_speechanalyzer::session_locale(preferred, meeting_languages)
        .ok_or(anlg_transcribe_speechanalyzer::Error::NoSupportedSystemLanguage)
}

fn model_slot(model: &LocalModel) -> usize {
    usize::from(matches!(model, LocalModel::GgufLlm(_)))
}

async fn stop_running(running: &mut Option<RunningModel>) -> Result<()> {
    if let Some(current) = running.as_mut()
        && current.child.try_wait().map_err(failure)?.is_none()
    {
        current.child.kill().await.map_err(failure)?;
        current.child.wait().await.map_err(failure)?;
    }
    *running = None;
    Ok(())
}

fn download_status(
    status: &str,
    percent: Option<u8>,
    error: Option<String>,
) -> Option<DownloadStatus> {
    match status {
        "ready" => Some(DownloadStatus::Completed),
        "downloading" => Some(DownloadStatus::Downloading(percent.unwrap_or(0))),
        _ => error.map(DownloadStatus::Failed),
    }
}

fn free_port() -> Result<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .map(|address| address.port())
        .map_err(failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn models_whose_engine_is_not_in_the_build_are_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let engines = tempfile::tempdir().unwrap();
        let service = ModelService::new(
            directory.path().to_owned(),
            EngineResources {
                argmax: engines.path().join("argmax"),
                llama_server: engines.path().join("llama-server"),
                argmax_api_key: "key".into(),
            },
        );
        let am = LocalModel::Am(anlg_local_model::AmModel::ParakeetV2);
        let gguf = LocalModel::GgufLlm(anlg_local_model::GgufLlmModel::Llama3p2_3bQ4);
        for model in [am, gguf.clone()] {
            if !model.is_available_on_current_platform() {
                assert_eq!(
                    service.state(model).await.unwrap().unavailable,
                    Some(UNAVAILABLE_ON_PLATFORM)
                );
                continue;
            }
            assert_eq!(
                service.state(model.clone()).await.unwrap().unavailable,
                Some(NOT_IN_BUILD)
            );
            let download = service.download(model.clone()).await.unwrap_err();
            let start = service
                .start(model.clone(), CancellationToken::new())
                .await
                .unwrap_err();
            for error in [download, start] {
                assert!(
                    error.to_string().contains("not available in this build"),
                    "{error}"
                );
            }
        }

        std::fs::write(engines.path().join("llama-server"), b"").unwrap();
        if gguf.is_available_on_current_platform() {
            assert_eq!(service.state(gguf).await.unwrap().unavailable, None);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_device_only_engine_starts_without_a_prompt_cache() {
        let directory = tempfile::tempdir().unwrap();
        let engine = directory.path().join("llama-server");
        crate::platform::process::write_test_script(
            &engine,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n",
        );
        let service = ModelService::new(
            directory.path().to_owned(),
            EngineResources {
                argmax: directory.path().join("argmax"),
                llama_server: engine,
                argmax_api_key: String::new(),
            },
        );
        let launched = || {
            let args = std::fs::read_to_string(directory.path().join("llama-server.args")).unwrap();
            args.lines().map(str::to_owned).collect::<Vec<_>>()
        };

        let stopped = service
            .start_language_model(directory.path().join("a.gguf"), CancellationToken::new())
            .await;
        assert!(stopped.is_err());
        assert!(
            launched()
                .windows(2)
                .any(|args| args == ["--cache-ram", "0"])
        );

        let gguf = anlg_local_model::GgufLlmModel::Llama3p2_3bQ4;
        let model = LocalModel::GgufLlm(gguf.clone());
        if model.is_available_on_current_platform() {
            let path = model.install_path(directory.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(gguf.model_size()).unwrap();
            assert!(
                service
                    .start(model, CancellationToken::new())
                    .await
                    .is_err()
            );
            let args = launched();
            assert!(args.contains(&path.display().to_string()));
            assert!(!args.iter().any(|arg| arg == "--cache-ram"));
        }
    }

    #[tokio::test]
    async fn soniqo_batch_start_checks_availability_without_opening_live_session() {
        let directory = tempfile::tempdir().unwrap();
        let engines = tempfile::tempdir().unwrap();
        let service = ModelService::new(
            directory.path().to_owned(),
            EngineResources {
                argmax: engines.path().join("argmax"),
                llama_server: engines.path().join("llama-server"),
                argmax_api_key: String::new(),
            },
        );
        let batch = LocalModel::Soniqo(anlg_local_model::SoniqoModel::ParakeetBatch);
        match service.start(batch.clone(), CancellationToken::new()).await {
            Ok(url) => assert_eq!(url, anlg_transcribe_soniqo::LOCAL_BASE_URL),
            Err(error) => {
                let message = error.to_string();
                assert!(
                    !message.contains("realtime transcription"),
                    "batch start should not require realtime capability: {message}"
                );
                if batch.is_available_on_current_platform() {
                    assert!(
                        message.contains("Download"),
                        "unexpected error on supported platform: {message}"
                    );
                } else {
                    assert!(
                        message.contains("Apple Silicon"),
                        "unexpected error on unsupported platform: {message}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn in_process_model_delete_and_cancel_reject_while_capture_is_active() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let engines = tempfile::tempdir().unwrap();
        let capturing = Arc::new(AtomicBool::new(true));
        let capture_flag = capturing.clone();
        let service = ModelService::new(
            directory.path().to_owned(),
            EngineResources {
                argmax: engines.path().join("argmax"),
                llama_server: engines.path().join("llama-server"),
                argmax_api_key: String::new(),
            },
        )
        .with_capture_active(Arc::new(move || capture_flag.load(Ordering::SeqCst)));

        let soniqo = LocalModel::Soniqo(anlg_local_model::SoniqoModel::ParakeetStreaming);
        let apple_speech = LocalModel::AppleSpeech(anlg_local_model::AppleSpeechModel::Default);
        for model in [soniqo.clone(), apple_speech.clone()] {
            let delete_err = service.delete(model.clone()).await.unwrap_err().to_string();
            assert!(delete_err.contains("recording"), "{delete_err}");
            let cancel_err = service.cancel(model.clone()).await.unwrap_err().to_string();
            assert!(cancel_err.contains("recording"), "{cancel_err}");
            if model.is_available_on_current_platform() {
                assert!(service.state(model.clone()).await.unwrap().in_use);
            }
        }

        capturing.store(false, Ordering::SeqCst);
        for model in [soniqo, apple_speech] {
            if model.is_available_on_current_platform() {
                assert!(!service.state(model).await.unwrap().in_use);
            }
        }
    }
}
