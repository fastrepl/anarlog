//! Shipping's dictation recorder (`plugins/dictation/src/recorder.rs`): one owner records the
//! microphone into a temporary 16 kHz WAV, reporting its level and an optional live preview.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anlg_audio::AudioProvider;
use desktop_runtime::{Result, ServiceError};
use futures::StreamExt;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::preview::{Preview, PreviewConfig};

pub const SAMPLE_RATE: u32 = 16_000;
const CHUNK_SIZE: usize = 1_600;
const MAX_RECORDING_SECONDS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    Amplitude(f32),
    Transcript { text: String, partial: String },
    PreviewUnavailable,
}

pub type Updates = Arc<dyn Fn(Update) + Send + Sync>;

#[derive(Debug)]
pub struct Recorded {
    pub path: PathBuf,
    pub duration_ms: u64,
    /// The live preview's final text, when it finished cleanly.
    pub transcript: Option<String>,
}

enum StopMode {
    Finalize,
    Discard,
}

struct Active {
    owner: String,
    stop: oneshot::Sender<StopMode>,
    task: JoinHandle<Result<Recorded>>,
}

enum RecorderState {
    Idle,
    Recording(Active),
    Releasing,
}

struct ClearReleasing<'a>(&'a Mutex<RecorderState>);

impl Drop for ClearReleasing<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*state, RecorderState::Releasing) {
            *state = RecorderState::Idle;
        }
    }
}

pub struct Recorder {
    runtime: tokio::runtime::Handle,
    state: Mutex<RecorderState>,
    completed: Mutex<HashSet<PathBuf>>,
}

fn failed(message: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(message.to_string().into())
}

fn already_recording() -> ServiceError {
    failed("voice recording is already active")
}

impl Recorder {
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            state: Mutex::new(RecorderState::Idle),
            completed: Mutex::new(HashSet::new()),
        }
    }

    /// Opens the microphone; blocks while the device starts.
    pub fn start(
        &self,
        audio: Arc<dyn AudioProvider>,
        microphone: Option<String>,
        owner: String,
        preview: Option<PreviewConfig>,
        updates: Option<Updates>,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*state, RecorderState::Idle) {
            return Err(already_recording());
        }
        // Capture streams spawn their reader on the current Tokio runtime.
        let _runtime = self.runtime.enter();
        let stream = audio
            .open_mic_capture(microphone, SAMPLE_RATE, CHUNK_SIZE)
            .map_err(|error| failed(format!("microphone capture failed: {error}")))?;
        let (_, path) = tempfile::Builder::new()
            .prefix("anarlog-dictation-")
            .suffix(".wav")
            .tempfile()
            .and_then(|file| file.keep().map_err(|error| error.error))
            .map_err(|error| failed(format!("voice recording failed: {error}")))?;
        let (stop_tx, stop_rx) = oneshot::channel();
        let task = {
            let handle = self.runtime.clone();
            self.runtime.spawn(async move {
                let preview = preview
                    .zip(updates.clone())
                    .map(|(config, updates)| Preview::start(&handle, config, updates));
                let result = record(
                    stream,
                    stop_rx,
                    &path,
                    preview,
                    updates,
                    tokio::time::sleep(std::time::Duration::from_secs(MAX_RECORDING_SECONDS)),
                )
                .await;
                if result.is_err() {
                    let _ = std::fs::remove_file(&path);
                }
                result
            })
        };
        *state = RecorderState::Recording(Active {
            owner,
            stop: stop_tx,
            task,
        });
        Ok(())
    }

    pub async fn stop(&self, owner: &str) -> Result<Recorded> {
        let active = self
            .take(owner)?
            .ok_or_else(|| failed("voice recording is not active"))?;
        let _clear = ClearReleasing(&self.state);
        let _ = active.stop.send(StopMode::Finalize);
        let recorded = active
            .task
            .await
            .map_err(|error| failed(format!("voice recording task failed: {error}")))??;
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(recorded.path.clone());
        Ok(recorded)
    }

    pub async fn cancel(&self, owner: &str) -> Result<()> {
        let Some(active) = self.take(owner)? else {
            return Ok(());
        };
        let _clear = ClearReleasing(&self.state);
        let _ = active.stop.send(StopMode::Discard);
        match active.task.await {
            Ok(Ok(recorded)) => {
                let _ = std::fs::remove_file(recorded.path);
            }
            Ok(Err(_)) => {}
            Err(error) => return Err(failed(format!("voice recording task failed: {error}"))),
        }
        Ok(())
    }

    /// Deletes a finished recording; only files this recorder produced can be removed.
    pub fn discard(&self, path: &Path) -> Result<()> {
        if !self
            .completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path)
        {
            return Err(failed("unknown voice recording"));
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(failed(format!("voice recording failed: {error}"))),
        }
    }

    fn take(&self, owner: &str) -> Result<Option<Active>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *state, RecorderState::Idle) {
            RecorderState::Idle => Ok(None),
            RecorderState::Recording(active) if active.owner == owner => {
                *state = RecorderState::Releasing;
                Ok(Some(active))
            }
            RecorderState::Recording(active) => {
                *state = RecorderState::Recording(active);
                Err(already_recording())
            }
            RecorderState::Releasing => {
                *state = RecorderState::Releasing;
                Err(already_recording())
            }
        }
    }
}

/// Microphone level as shipping reports it: frame RMS, scaled and clamped to 0..1.
pub fn amplitude(samples: &[f32]) -> f32 {
    let sum: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
    let rms = (sum / samples.len().max(1) as f64).sqrt();
    (rms * 8.0).clamp(0.0, 1.0) as f32
}

async fn record(
    mut stream: anlg_audio::CaptureStream,
    mut stop: oneshot::Receiver<StopMode>,
    path: &Path,
    mut preview: Option<Preview>,
    updates: Option<Updates>,
    deadline: impl std::future::Future<Output = ()>,
) -> Result<Recorded> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let recording = |error: hound::Error| failed(format!("voice recording failed: {error}"));
    let mut writer = hound::WavWriter::create(path, spec).map_err(recording)?;
    tokio::pin!(deadline);
    let mut samples_written = 0_u64;
    let mut stop_mode: Option<StopMode> = None;
    loop {
        tokio::select! {
            mode = &mut stop => {
                stop_mode = Some(mode.unwrap_or(StopMode::Discard));
                break;
            }
            _ = &mut deadline => break,
            next = stream.next() => {
                let Some(frame) = next else { break };
                let frame = frame.map_err(|error| failed(format!("microphone capture failed: {error}")))?;
                let samples = frame.preferred_mic();
                for sample in samples.iter() {
                    writer.write_sample(*sample).map_err(recording)?;
                }
                samples_written += samples.len() as u64;
                if let Some(updates) = &updates {
                    updates(Update::Amplitude(amplitude(&samples)));
                    if preview.as_ref().is_some_and(|preview| !preview.send(&samples)) {
                        preview = None;
                    }
                }
            }
        }
    }
    writer.finalize().map_err(recording)?;
    let stop_mode = stop_mode.unwrap_or_else(|| stop.try_recv().unwrap_or(StopMode::Discard));
    let transcript = match (preview, stop_mode) {
        (Some(preview), StopMode::Finalize) => preview.finish().await,
        _ => None,
    };
    Ok(Recorded {
        path: path.to_path_buf(),
        duration_ms: samples_written.saturating_mul(1_000) / u64::from(SAMPLE_RATE),
        transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn test_preview(runtime: &tokio::runtime::Handle, text: &'static str) -> Preview {
        let (sender, mut receiver) = mpsc::channel(4);
        let cancellation = CancellationToken::new();
        let cancelled = cancellation.clone();
        let task = runtime.spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => Err(()),
                () = async { while receiver.recv().await.is_some() {} } => Ok(text.to_owned()),
            }
        });
        Preview::from_task(sender, task, cancellation)
    }

    #[test]
    fn queued_finalize_still_finalizes_live_preview_when_deadline_or_stream_exits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();

        runtime.block_on(async {
            // Simultaneous deadline expiry must still honor a queued Finalize.
            for attempt in 0..32 {
                let path = dir.path().join(format!("deadline-finalize-{attempt}.wav"));
                let (stop_tx, stop_rx) = oneshot::channel();
                stop_tx.send(StopMode::Finalize).ok().unwrap();
                let preview = test_preview(runtime.handle(), "finalized at deadline");
                let recorded = record(
                    anlg_audio::CaptureStream::new(futures::stream::pending()),
                    stop_rx,
                    &path,
                    Some(preview),
                    None,
                    std::future::ready(()),
                )
                .await
                .unwrap();
                assert_eq!(
                    recorded.transcript.as_deref(),
                    Some("finalized at deadline")
                );
            }

            // Explicit Discard queued at deadline must still discard the preview.
            for attempt in 0..16 {
                let path = dir.path().join(format!("deadline-discard-{attempt}.wav"));
                let (stop_tx, stop_rx) = oneshot::channel();
                stop_tx.send(StopMode::Discard).ok().unwrap();
                let preview = test_preview(runtime.handle(), "should be discarded");
                let recorded = record(
                    anlg_audio::CaptureStream::new(futures::stream::pending()),
                    stop_rx,
                    &path,
                    Some(preview),
                    None,
                    std::future::ready(()),
                )
                .await
                .unwrap();
                assert_eq!(recorded.transcript, None);
            }

            // Clean stream exit must also honor a queued Finalize.
            for attempt in 0..32 {
                let path = dir.path().join(format!("stream-finalize-{attempt}.wav"));
                let (stop_tx, stop_rx) = oneshot::channel();
                stop_tx.send(StopMode::Finalize).ok().unwrap();
                let preview = test_preview(runtime.handle(), "finalized on stream exit");
                let recorded = record(
                    anlg_audio::CaptureStream::new(futures::stream::empty()),
                    stop_rx,
                    &path,
                    Some(preview),
                    None,
                    std::future::pending(),
                )
                .await
                .unwrap();
                assert_eq!(
                    recorded.transcript.as_deref(),
                    Some("finalized on stream exit")
                );
            }
        });
    }
}
