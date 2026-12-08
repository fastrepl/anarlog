//! On-device Whisper: whisper.cpp models downloaded in Manage local models, or a `.bin` file the
//! user picks (1.4's BYO-model), transcribed after recording by an in-process whisper.cpp
//! server. Intel Macs don't include the engine.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use anlg_local_model::WhisperModel;
use desktop_runtime::Result;

use super::failure;

/// The downloadable models, from `models.anarlog.so` like 1.x.
pub const MODELS: [WhisperModel; 7] = [
    WhisperModel::QuantizedTiny,
    WhisperModel::QuantizedTinyEn,
    WhisperModel::QuantizedBase,
    WhisperModel::QuantizedBaseEn,
    WhisperModel::QuantizedSmall,
    WhisperModel::QuantizedSmallEn,
    WhisperModel::QuantizedLargeTurbo,
];

/// Why whisper.cpp can't run on this computer, if it can't.
pub fn unavailable() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return Some("Requires Apple Silicon.");
    }
    // The engine is built for x86-64-v3 (AVX2, FMA, F16C) rather than the build machine's CPU.
    #[cfg(target_arch = "x86_64")]
    if !(std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("fma")
        && std::is_x86_feature_detected!("f16c")
        && std::is_x86_feature_detected!("bmi2"))
    {
        return Some("Requires a processor with AVX2.");
    }
    None
}

const GGUF_MAGIC: &[u8; 4] = b"GGUF";

#[derive(Debug)]
pub struct ModelFile {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
}

/// Shipping's `inspect_custom_model_path`: an absolute path to a whisper.cpp `.bin` file,
/// canonicalized. transcribe.cpp GGUF models are recognized and refused.
pub fn inspect(path: &Path) -> Result<ModelFile> {
    let invalid = |reason: &str| failure(format!("Invalid local transcription model: {reason}"));
    if !path.is_absolute() {
        return Err(invalid("Model path must be absolute"));
    }
    let path = std::fs::canonicalize(path)
        .map_err(|error| invalid(&format!("Model file is unavailable: {error}")))?;
    let metadata = path
        .metadata()
        .map_err(|error| invalid(&format!("Model file is unavailable: {error}")))?;
    if !metadata.is_file() {
        return Err(invalid("Model path must point to a file"));
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(extension.as_deref(), Some("bin" | "gguf")) {
        return Err(invalid(
            "Select a whisper.cpp .bin or transcribe.cpp .gguf model",
        ));
    }
    let mut magic = [0_u8; 4];
    let is_gguf = File::open(&path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == GGUF_MAGIC;
    if extension.as_deref() == Some("gguf") && !is_gguf {
        return Err(invalid("The selected file is not a valid GGUF model"));
    }
    if is_gguf {
        return Err(failure(
            "transcribe.cpp GGUF models are not supported yet. Select a whisper.cpp .bin model instead",
        ));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Model filename is not valid UTF-8"))?
        .to_owned();
    path.to_str()
        .ok_or_else(|| invalid("Model path is not valid UTF-8"))?;
    Ok(ModelFile {
        path,
        name,
        size_bytes: metadata.len(),
    })
}

/// A whisper.cpp server per model file, started on first use. Choosing another file keeps the
/// earlier file's server, so a batch that already resolved its URL can still reach it; an idle
/// server holds no model.
#[derive(Default)]
pub struct Engine {
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    servers: tokio::sync::Mutex<std::collections::HashMap<PathBuf, Server>>,
}

impl Engine {
    /// Checks `path` and returns the base URL of a whisper.cpp server for it.
    pub async fn start(&self, path: &Path) -> Result<String> {
        if let Some(reason) = unavailable() {
            return Err(failure(format!(
                "On-device Whisper can't run on this computer: {reason}"
            )));
        }
        let file = inspect(path)?;
        self.serve(file.path).await
    }

    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    async fn serve(&self, _: PathBuf) -> Result<String> {
        unreachable!("unavailable() refuses Intel Macs")
    }

    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    async fn serve(&self, path: PathBuf) -> Result<String> {
        self.serve_loadable(path, |path| {
            anlg_whisper_local::LoadedWhisper::builder()
                .model_path(path.to_string_lossy().into_owned())
                .build()
                .map(drop)
                .map_err(|error| failure(format!("Could not load the whisper.cpp model: {error}")))
        })
        .await
    }

    /// `load` checks that whisper.cpp can load the file before its server starts.
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    async fn serve_loadable(
        &self,
        path: PathBuf,
        load: impl FnOnce(PathBuf) -> Result<()> + Send + 'static,
    ) -> Result<String> {
        let mut servers = self.servers.lock().await;
        servers.retain(|_, running| !running.task.is_finished());
        if let Some(running) = servers.get(&path) {
            return Ok(running.url.clone());
        }
        let probe = path.clone();
        tokio::task::spawn_blocking(move || load(probe))
            .await
            .map_err(failure)??;
        let router = anlg_transcribe_whisper_local::TranscribeService::builder()
            .model_path(path.clone())
            .build()
            .into_router(|error: String| async move {
                (axum::http::StatusCode::INTERNAL_SERVER_ERROR, error)
            });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(failure)?;
        let url = format!("http://{}/v1", listener.local_addr().map_err(failure)?);
        let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = stopped.await;
            });
            if let Err(error) = serve.await {
                tracing::warn!(%error, "whisper_server_failed");
            }
        });
        servers.insert(
            path,
            Server {
                url: url.clone(),
                shutdown: Some(shutdown),
                task,
            },
        );
        Ok(url)
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
struct Server {
    url: String,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_file_rejects_paths_whisper_cpp_cannot_load() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("ggml-small.bin");
        std::fs::write(&bin, b"ggml").unwrap();
        let file = inspect(&bin).unwrap();
        assert_eq!(file.name, "ggml-small.bin");
        assert_eq!(file.size_bytes, 4);

        for (name, contents, expected) in [
            ("missing.bin", None, "unavailable"),
            ("model.pt", Some(&b"model"[..]), ".bin"),
            ("whisper.gguf", Some(&b"GGUF"[..]), "not supported yet"),
            ("whisper.gguf", Some(&b"nope"[..]), "not a valid GGUF"),
        ] {
            let path = directory.path().join(name);
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let error = inspect(&path).unwrap_err().to_string();
            assert!(error.contains(expected), "{name}: {error}");
        }
        let error = inspect(Path::new("ggml-small.bin"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("absolute"), "{error}");
    }

    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    #[tokio::test]
    async fn choosing_another_model_file_keeps_the_earlier_files_server() {
        let engine = Engine::default();
        let first = engine
            .serve_loadable(PathBuf::from("/models/first.bin"), |_| Ok(()))
            .await
            .unwrap();
        let second = engine
            .serve_loadable(PathBuf::from("/models/second.bin"), |_| Ok(()))
            .await
            .unwrap();
        assert_ne!(first, second);

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let address = first.trim_start_matches("http://").trim_end_matches("/v1");
        tokio::net::TcpStream::connect(address).await.unwrap();
    }
}
