use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anlg_listener2_core::{BatchEvent, BatchFailureKind, BatchParams, BatchRuntime, run_batch};
use anlg_transcript::{
    BatchRefinementOutcome, BatchRefinementRequest, BatchRefinementSource,
    BatchTranscriptPromotion, StoredLiveTranscriptDelta, StoredSpeakerHint, StoredTranscriptWord,
};
use desktop_runtime::{
    CancellationToken, Result, RuntimeHandle, ServiceError, Services, SessionId,
};
use futures::{
    StreamExt,
    channel::mpsc,
    future::{BoxFuture, FutureExt, LocalBoxFuture, Shared},
};
use gpui::{
    App, AppContext, Bounds, Context, Entity, EventEmitter, ExternalPaths, Global, IntoElement,
    SharedString, Window, canvas, div, point, prelude::*, px, rgba, size, svg,
};
use owhisper_interface::batch::Response;
use serde_json::{Value, json};

use super::config::{self, ProviderServices, normalize_keywords};
use super::model::{Retention, failure};
use super::playback::Command;
use super::retention::{Activities, Activity, session_directory};
use super::{MeetingServices, resend, speaker, store::statement};
use crate::application::{
    lock::{NoteAccess, note_access},
    toasts,
};
use crate::platform::dialogs::{DialogAdapter, FileFilter, NativePicker, Picker};
use crate::ui::theme::{Theme, radius};

pub const AUDIO_EXTENSIONS: [&str; 9] = [
    "wav", "mp3", "ogg", "opus", "mp4", "m4a", "flac", "webm", "aac",
];
const TRANSCRIPT_EXTENSIONS: [&str; 2] = ["vtt", "srt"];
const EMPTY_TRANSCRIPT: &str = "No speech was detected in the audio.";
const INCOMPLETE_TRANSCRIPT: &str = "The new transcription returned much less text. Your saved transcript and recording were kept. Try transcribing again.";
const NO_PROVIDER: &str =
    "STT connection is not available. Please configure your speech-to-text provider.";
const MISSING_RECORDING: &str = "Recording not found. It may have been deleted.";
const CHANGED_TRANSCRIPT: &str = "The transcript changed, so nothing was replaced.";
const SYNTHETIC_TEXT_WORD_SECONDS: f64 = 0.4;
const MIXED_CAPTURE: f64 = 2.;

pub const RETRY_TITLE: &str = "Transcription stopped";
pub const RETRY_DESCRIPTION: &str = "Some audio may already have been sent to your transcription provider, so Anarlog won't send it again unless you retry.";

pub(crate) fn retry_toast_id(session: &SessionId) -> String {
    format!("transcription-retry-{}", session.0)
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub fn is_audio(path: &Path) -> bool {
    AUDIO_EXTENSIONS.contains(&extension(path).as_str())
}

pub fn single_audio(paths: &ExternalPaths) -> Option<PathBuf> {
    match paths.paths() {
        [path] if is_audio(path) || extension(path) == "qta" => Some(path.clone()),
        _ => None,
    }
}

fn is_transcript(path: &Path) -> bool {
    TRANSCRIPT_EXTENSIONS.contains(&extension(path).as_str())
}

pub type Progress = Arc<dyn Fn(f64) + Send + Sync>;

pub type Warn = Arc<dyn Fn(String) + Send + Sync>;

pub struct Transcription {
    pub response: Response,
    pub provider: String,
    pub model: String,
    pub coverage: Option<anlg_listener2_core::CoverageCounts>,
}

pub type Transcriber = Arc<
    dyn Fn(
            SessionId,
            PathBuf,
            Progress,
            Warn,
            CancellationToken,
        ) -> BoxFuture<'static, Result<Transcription>>
        + Send
        + Sync,
>;

pub struct TranscriberGlobal(pub Transcriber);
impl Global for TranscriberGlobal {}

pub trait Files {
    fn pick(
        &self,
        request: Picker,
        cx: &mut App,
    ) -> LocalBoxFuture<'static, Result<Option<PathBuf>>>;
    fn open_folder(&self, path: &Path, cx: &mut App);
}

struct SystemFiles;

impl Files for SystemFiles {
    fn pick(
        &self,
        request: Picker,
        cx: &mut App,
    ) -> LocalBoxFuture<'static, Result<Option<PathBuf>>> {
        NativePicker.pick(request, cx)
    }

    fn open_folder(&self, path: &Path, cx: &mut App) {
        cx.open_with_system(path);
    }
}

pub struct FilesGlobal(pub Rc<dyn Files>);
impl Global for FilesGlobal {}

fn files(cx: &App) -> Rc<dyn Files> {
    cx.try_global::<FilesGlobal>()
        .map(|files| files.0.clone())
        .unwrap_or_else(|| Rc::new(SystemFiles))
}

pub fn provider_transcriber(services: ProviderServices) -> Transcriber {
    Arc::new(
        move |session: SessionId,
              path: PathBuf,
              progress: Progress,
              warn: Warn,
              cancellation: CancellationToken|
              -> BoxFuture<'static, Result<Transcription>> {
            let services = services.clone();
            Box::pin(async move {
                let requested = std::time::Instant::now();
                let mut provider = None;
                let mut kind = None;
                let result = async {
                    let request = crate::dictation::transcribe::Request {
                        preferences: config::preferences(&services.runtime).await?,
                    };
                    let target = crate::dictation::transcribe::target(&services, &request).await?;
                    let name = target.provider.to_string();
                    provider = Some(name.clone());
                    if let Some(replaced) = &target.replaced {
                        warn(replaced.clone());
                    }
                    let (_, participants, mut keywords) =
                        services.session_hints(session.clone()).await?;
                    keywords.extend(request.keywords());
                    normalize_keywords(&mut keywords);
                    let speakers = participants.iter().collect::<HashSet<_>>().len() as u32;
                    let model = target.model.clone();
                    let languages = target.languages(&request);
                    let params = BatchParams {
                        session_id: session.0.to_string(),
                        provider: target.provider,
                        file_path: path
                            .to_str()
                            .ok_or_else(|| failure("Audio path is not valid UTF-8."))?
                            .into(),
                        model: Some(target.model),
                        base_url: target.base_url,
                        api_key: target.api_key,
                        languages,
                        keywords,
                        num_speakers: (speakers > 1).then_some(speakers),
                        min_speakers: None,
                        max_speakers: None,
                        known_speakers: Vec::new(),
                    };
                    let batch = Arc::new(Batch {
                        cancellation: cancellation.clone(),
                        progress,
                    });
                    let sent = !resend::on_device(&params.provider)
                        && resend::sent(&session, resend::SAVED_AUDIO);
                    if cancellation.is_cancelled() {
                        if sent {
                            resend::settle(&services.runtime, &session, resend::SAVED_AUDIO);
                        }
                        return Err(ServiceError::Cancelled);
                    }
                    let output = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Err(ServiceError::Cancelled),
                        result = run_batch(batch, params) => result.map_err(|error| match error.kind() {
                            BatchFailureKind::Cancelled => ServiceError::Cancelled,
                            failed => {
                                kind = Some(failed);
                                failure(error)
                            }
                        })?,
                    };
                    Ok::<_, ServiceError>(Transcription {
                        response: output.response,
                        provider: name,
                        model,
                        coverage: output.coverage,
                    })
                }
                .await;
                if let Err(error) = &result {
                    report_provider_failure(error, provider.as_deref(), kind, requested.elapsed());
                }
                result
            })
        },
    )
}

fn report_provider_failure(
    error: &ServiceError,
    provider: Option<&str>,
    kind: Option<BatchFailureKind>,
    latency: std::time::Duration,
) {
    if matches!(error, ServiceError::Cancelled) {
        return;
    }
    let [failure_stage, error_code, retryable, attempt] = match kind {
        Some(kind) => crate::telemetry::failure_code_properties("provider", kind.as_str()),
        None => crate::telemetry::failure_properties(error, "provider"),
    };
    let mut properties = vec![
        ("mode", json!("batch")),
        (
            "transcription_latency_ms",
            json!(latency.as_millis() as u64),
        ),
        failure_stage,
        error_code,
        retryable,
        attempt,
    ];
    if let Some(provider) = provider {
        properties.push(("provider", json!(provider)));
    }
    crate::telemetry::track("transcription_failed", &properties);
    crate::telemetry::capture_operational_error_with_code(
        "transcription",
        Some("provider"),
        &error.to_string(),
        provider,
        kind.map(BatchFailureKind::as_str),
    );
}

struct Batch {
    cancellation: CancellationToken,
    progress: Progress,
}

impl BatchRuntime for Batch {
    fn emit(&self, event: BatchEvent) {
        if let BatchEvent::BatchResponseStreamed { event, .. } = event {
            (self.progress)(event.percentage());
        }
    }
    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

struct ImportProgress(Progress);

impl anlg_fs_sync_core::runtime::AudioImportRuntime for ImportProgress {
    fn emit(&self, event: anlg_fs_sync_core::runtime::AudioImportEvent) {
        if let anlg_fs_sync_core::runtime::AudioImportEvent::Progress { percentage, .. } = event {
            (self.0)(percentage);
        }
    }
}

pub async fn import_audio(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
    source: PathBuf,
    progress: Progress,
) -> Result<PathBuf> {
    let id = session.0.to_string();
    let target = directory.clone();
    let path = tokio::task::spawn_blocking(move || {
        let imported = anlg_fs_sync_core::audio::import_to_session(
            &ImportProgress(progress),
            &id,
            &target,
            &source,
        )
        .map_err(failure)?;
        match std::fs::remove_file(target.join(".delete-audio-on-stop")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failure(error)),
        }
        Ok(imported)
    })
    .await
    .map_err(failure)??;
    let _ = catalog_session_audio(runtime, directory, session).await;
    Ok(path)
}

fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut size_bytes = 0_u64;
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
        size_bytes = size_bytes
            .checked_add(bytes_read as u64)
            .ok_or_else(|| std::io::Error::other("audio_file_too_large"))?;
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            write!(&mut output, "{byte:02x}").unwrap();
            output
        });
    Ok((size_bytes, sha256))
}

fn audio_file_metadata(
    path: &Path,
) -> std::io::Result<anlg_fs_sync_core::audio::AudioFileMetadata> {
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "audio_filename_missing",
        ));
    };
    let content_type = match filename {
        "audio.mp3" => "audio/mpeg",
        "audio.wav" => "audio/wav",
        "audio.ogg" => "audio/ogg",
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsupported_audio_filename",
            ));
        }
    };
    let (size_bytes, sha256) = hash_file(path)?;
    Ok(anlg_fs_sync_core::audio::AudioFileMetadata {
        filename: filename.to_string(),
        content_type: content_type.to_string(),
        size_bytes,
        sha256,
    })
}

pub(crate) async fn catalog_session_audio(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
) -> Result<()> {
    let metadata =
        tokio::task::spawn_blocking(move || anlg_fs_sync_core::audio::metadata(&directory))
            .await
            .map_err(failure)?
            .map_err(failure)?
            .ok_or_else(|| failure("audio_path_not_found"))?;
    catalog_session_audio_metadata(runtime, metadata, session, false).await
}

pub(crate) async fn catalog_session_audio_file(
    runtime: &RuntimeHandle,
    audio_path: PathBuf,
    session: SessionId,
    untranscribed: bool,
) -> Result<()> {
    let metadata = tokio::task::spawn_blocking(move || audio_file_metadata(&audio_path))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    catalog_session_audio_metadata(runtime, metadata, session, untranscribed).await
}

async fn catalog_session_audio_metadata(
    runtime: &RuntimeHandle,
    metadata: anlg_fs_sync_core::audio::AudioFileMetadata,
    session: SessionId,
    untranscribed: bool,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            let session = session.0.to_string();
            let attachment = format!("session-audio:{session}");
            let size = i64::try_from(metadata.size_bytes).map_err(failure)?;
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let delete_job = uuid::Uuid::new_v4().to_string();
            anlg_db_app::enqueue_replaced_attachment_delete_by_id(
                &mut transaction,
                &delete_job,
                &session,
                &attachment,
                &metadata.sha256,
                size,
            )
            .await
            .map_err(failure)?;
            let updated = anlg_db_app::update_session_audio_attachment(
                &mut transaction,
                &metadata.filename,
                &metadata.content_type,
                size,
                &metadata.sha256,
                &attachment,
                &session,
            )
            .await
            .map_err(failure)?;
            let inserted = anlg_db_app::insert_session_audio_attachment(
                &mut transaction,
                &attachment,
                &metadata.filename,
                &metadata.content_type,
                size,
                &metadata.sha256,
                &session,
            )
            .await
            .map_err(failure)?;
            if updated + inserted != 1 {
                let _ = transaction.rollback().await;
                return Err(failure("audio session is unavailable"));
            }
            let local_state = anlg_db_app::upsert_attachment_local_state_by_id(
                &mut transaction,
                &attachment,
                &session,
            )
            .await
            .map_err(failure)?;
            if local_state != 1 {
                let _ = transaction.rollback().await;
                return Err(failure("audio local state row count mismatch"));
            }
            let upload_job = uuid::Uuid::new_v4().to_string();
            anlg_db_app::enqueue_attachment_upload_by_id(
                &mut transaction,
                &upload_job,
                &session,
                &attachment,
            )
            .await
            .map_err(failure)?;
            if untranscribed {
                sqlx::query(
                    "UPDATE session_attachments SET metadata_json = json_set(metadata_json, '$.untranscribed_audio', json('true')) WHERE id = ? AND json_valid(metadata_json)",
                )
                .bind(&attachment)
                .execute(&mut *transaction)
                .await
                .map_err(failure)?;
            }
            transaction.commit().await.map_err(failure)
        })?
        .receive()
        .await
}

pub(crate) async fn mark_session_audio_transcription_complete(
    runtime: &RuntimeHandle,
    session: SessionId,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let untranscribed: bool = sqlx::query_scalar(HAS_UNTRANSCRIBED_AUDIO)
                .bind(session.0.as_ref())
                .fetch_one(&mut *transaction)
                .await
                .map_err(failure)?;
            if !untranscribed {
                anlg_db_app::mark_session_audio_transcription_complete(
                    &mut transaction,
                    &session.0,
                )
                .await
                .map_err(failure)?;
            }
            transaction.commit().await.map_err(failure)
        })?
        .receive()
        .await
}

const MARK_ARCHIVE_TRANSCRIBED: &str = "UPDATE session_attachments SET metadata_json = json_remove(json_set(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.transcript_status', 'complete'), '$.untranscribed_audio'), updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = 'session-audio:' || ? AND session_id = ? AND source_type = 'session_audio' AND source_id = 'primary' AND deleted_at IS NULL AND (sha256 = ? OR COALESCE(json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) <> 1)";

async fn mark_session_audio_archive_transcribed(
    transaction: &mut sqlx::SqliteConnection,
    session: &str,
    audio_sha256: Option<&str>,
) -> Result<bool> {
    let marked = sqlx::query(MARK_ARCHIVE_TRANSCRIBED)
        .bind(session)
        .bind(session)
        .bind(audio_sha256)
        .execute(&mut *transaction)
        .await
        .map_err(failure)?
        .rows_affected();
    if marked > 0 {
        return Ok(true);
    }
    let archived: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM session_attachments WHERE id = 'session-audio:' || ? AND deleted_at IS NULL)",
    )
    .bind(session)
    .fetch_one(transaction)
    .await
    .map_err(failure)?;
    Ok(!archived)
}

const HAS_UNTRANSCRIBED_AUDIO: &str = "SELECT EXISTS (SELECT 1 FROM session_attachments WHERE id = 'session-audio:' || ? AND deleted_at IS NULL AND COALESCE(json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) = 1)";

pub(crate) async fn resolve_session_audio_eviction_sha(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
) -> Result<Option<String>> {
    let primary_files = tokio::task::spawn_blocking(move || {
        if std::fs::symlink_metadata(&directory)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Ok(Vec::new());
        }
        anlg_fs_sync_core::audio::primary_files_metadata(&directory).map_err(failure)
    })
    .await
    .map_err(failure)??;
    let state = runtime
        .submit(move |services| async move {
            anlg_db_app::get_session_audio_eviction_state(services.db.pool(), &session.0)
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    if !primary_files.is_empty() {
        if let Some(ref state) = state
            && !state.catalog_sha256.is_empty()
            && primary_files
                .iter()
                .any(|meta| meta.sha256 == state.catalog_sha256)
        {
            return Ok(Some(state.catalog_sha256.clone()));
        }
        return Ok(Some(primary_files[0].sha256.clone()));
    }
    Ok(state.and_then(|state| {
        if state.pending_unlink {
            Some(state.absent_sha256)
        } else if state.local_present || state.deleted {
            Some(state.catalog_sha256)
        } else {
            None
        }
    }))
}

pub(crate) async fn begin_session_audio_unlink(
    runtime: &RuntimeHandle,
    session: SessionId,
    expected_sha256: String,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            anlg_db_app::begin_session_audio_unlink(
                services.db.pool(),
                &session.0,
                &expected_sha256,
            )
            .await
            .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

pub(crate) async fn finish_session_audio_unlink(
    runtime: &RuntimeHandle,
    session: SessionId,
    expected_sha256: String,
) -> Result<()> {
    runtime
        .submit(move |services| async move {
            anlg_db_app::finish_session_audio_unlink(
                services.db.pool(),
                &session.0,
                &expected_sha256,
            )
            .await
            .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

async fn read_source_metadata(
    source: PathBuf,
) -> Option<anlg_fs_sync_core::audio::AudioSourceMetadata> {
    tokio::task::spawn_blocking(move || anlg_fs_sync_core::audio::source_metadata(&source).ok())
        .await
        .ok()
        .flatten()
}

async fn date_note(
    runtime: &RuntimeHandle,
    session: SessionId,
    metadata: Option<anlg_fs_sync_core::audio::AudioSourceMetadata>,
    normalized: Option<PathBuf>,
    dropped: bool,
) {
    let Some(metadata) = metadata else {
        return;
    };
    let date = tokio::task::spawn_blocking(move || {
        let anchor = if dropped {
            metadata.modified_at
        } else {
            metadata.created_at.or(metadata.modified_at)
        }?;
        let anchor = chrono::DateTime::parse_from_rfc3339(&anchor).ok()?;
        let duration = if dropped {
            0
        } else {
            normalized
                .as_deref()
                .and_then(|path| anlg_fs_sync_core::audio::source_metadata(path).ok())
                .and_then(|meta| meta.duration_ms)
                .or(metadata.duration_ms)
                .unwrap_or(0)
        };
        let date = anchor - chrono::Duration::milliseconds(i64::try_from(duration).ok()?);
        Some(
            date.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
    })
    .await
    .ok()
    .flatten();
    let Some(date) = date else {
        return;
    };
    if let Ok(reply) = runtime.submit(move |services| async move {
        services.executor.execute(
            "UPDATE sessions SET created_at = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?))) AND trim(event_json) = ''".into(),
            vec![json!(date), json!(session), super::access::param()],
        ).await.map_err(failure)?;
        Ok(())
    }) {
        let _ = reply.receive().await;
    }
}

pub async fn transcribe(
    runtime: &RuntimeHandle,
    session: SessionId,
    audio: PathBuf,
    transcriber: Transcriber,
    progress: Progress,
    warn: Warn,
    cancellation: CancellationToken,
) -> Result<()> {
    let replacement = request_replacement(
        session.clone(),
        audio,
        transcriber,
        progress,
        warn,
        cancellation,
    )
    .await?;
    replace_transcript(runtime, session, Arc::new(replacement), Names::Discard)
        .await
        .map(|_| ())
}

struct Replacement {
    started_at: chrono::DateTime<chrono::Utc>,
    provider: String,
    model: String,
    words: Vec<StoredTranscriptWord>,
    hints: Vec<StoredSpeakerHint>,
    audio_sha256: Option<String>,
    coverage: Vec<(&'static str, Value)>,
    latency_ms: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct Original {
    words: u64,
    names: u64,
}

struct Stored {
    original: Original,
    transcripts: Vec<BatchRefinementSource>,
    readable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmatchedPerson {
    pub name: Option<String>,
    pub is_self: bool,
}

#[derive(Clone)]
struct UnmatchedNames {
    replacement: Arc<Replacement>,
    original: Original,
    people: Vec<UnmatchedPerson>,
}

#[derive(Clone)]
enum Names {
    Discard,
    Carry { words: u64 },
    CarryAndLoseUnmatched(Original),
}

enum Replaced {
    Saved,
    NamesUnmatched {
        original: Original,
        human_ids: Vec<String>,
    },
    OriginalChanged,
}

async fn request_replacement(
    session: SessionId,
    audio: PathBuf,
    transcriber: Transcriber,
    progress: Progress,
    warn: Warn,
    cancellation: CancellationToken,
) -> Result<Replacement> {
    let started_at = chrono::Utc::now();
    let requested = std::time::Instant::now();
    let latency_ms = || json!(requested.elapsed().as_millis() as u64);
    let digest = |audio: PathBuf| async move {
        tokio::task::spawn_blocking(move || hash_file(&audio).map(|(_, sha256)| sha256))
            .await
            .ok()
            .and_then(|hashed| hashed.ok())
    };
    let before = digest(audio.clone()).await;
    let output = transcriber(
        session.clone(),
        audio.clone(),
        progress,
        warn,
        cancellation.clone(),
    )
    .await
    .map_err(|error| {
        if cancellation.is_cancelled() {
            ServiceError::Cancelled
        } else {
            error
        }
    })?;
    let after = digest(audio).await;
    let audio_sha256 = before.filter(|before| after.as_ref() == Some(before));
    if cancellation.is_cancelled() {
        return Err(ServiceError::Cancelled);
    }
    let provider_for_event = output.provider.clone();
    let coverage = crate::telemetry::coverage_properties(output.coverage);
    let (words, hints) = stored_words(&output.response, &output.provider);
    if words.is_empty() {
        crate::telemetry::track(
            "transcription_failed",
            &[
                &[
                    ("mode", json!("batch")),
                    ("failure_stage", json!("persist")),
                    ("provider", json!(provider_for_event)),
                    ("error_code", json!("empty_transcript")),
                    ("retryable", json!(false)),
                    ("attempt", json!(1)),
                    ("transcription_latency_ms", latency_ms()),
                ][..],
                &coverage,
            ]
            .concat(),
        );
        return Err(failure(EMPTY_TRANSCRIPT));
    }
    Ok(Replacement {
        started_at,
        provider: output.provider,
        model: output.model,
        words,
        hints,
        audio_sha256,
        coverage,
        latency_ms: requested.elapsed().as_millis() as u64,
    })
}

async fn replace_transcript(
    runtime: &RuntimeHandle,
    session: SessionId,
    replacement: Arc<Replacement>,
    names: Names,
) -> Result<Replaced> {
    let provider_for_event = replacement.provider.clone();
    let coverage = replacement.coverage.clone();
    let latency_ms = json!(replacement.latency_ms);
    let replaced = match runtime
        .submit(move |services| async move {
            save_whole_session(services.db.pool(), session, &replacement, names).await
        })?
        .receive()
        .await
    {
        Ok(replaced) => replaced,
        Err(error) => {
            if !matches!(error, ServiceError::Cancelled) {
                let [failure_stage, error_code, retryable, attempt] =
                    crate::telemetry::failure_properties(&error, "persist");
                crate::telemetry::track(
                    "transcription_failed",
                    &[
                        &[
                            ("mode", json!("batch")),
                            ("provider", json!(provider_for_event)),
                            failure_stage,
                            error_code,
                            retryable,
                            attempt,
                            ("transcription_latency_ms", latency_ms),
                        ][..],
                        &coverage,
                    ]
                    .concat(),
                );
                crate::telemetry::capture_operational_error(
                    "transcription",
                    Some("persist"),
                    &error.to_string(),
                    Some(&provider_for_event),
                    None,
                );
            }
            return Err(error);
        }
    };
    let Some(replaced) = replaced else {
        crate::telemetry::track(
            "transcription_failed",
            &[
                &[
                    ("mode", json!("batch")),
                    ("failure_stage", json!("persist")),
                    ("provider", json!(provider_for_event)),
                    ("error_code", json!("truncated_replacement")),
                    ("retryable", json!(false)),
                    ("attempt", json!(1)),
                    ("transcription_latency_ms", latency_ms),
                ][..],
                &coverage,
            ]
            .concat(),
        );
        return Err(failure(INCOMPLETE_TRANSCRIPT));
    };
    if matches!(replaced, Replaced::Saved) {
        crate::telemetry::track(
            "transcription_completed",
            &[
                &[
                    ("mode", json!("batch")),
                    ("provider", json!(provider_for_event)),
                    ("transcription_latency_ms", latency_ms),
                ][..],
                &coverage,
            ]
            .concat(),
        );
    }
    Ok(replaced)
}

fn content_hash(content: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;

    let mut hasher = std::hash::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

impl Stored {
    fn read(rows: Vec<anlg_db_app::BatchTranscriptRow>) -> Self {
        let unreadable: Vec<_> = rows
            .iter()
            .filter(|row| !names_readable(row))
            .map(|row| {
                (
                    row.words_json.clone(),
                    row.speaker_hints_json.clone(),
                    row.pending_delta_jsons.clone(),
                )
            })
            .collect();
        let transcripts: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let (words, hints) = anlg_transcript::normalize_stored_transcript(
                    &row.id,
                    serde_json::from_str(&row.words_json).unwrap_or_default(),
                    anlg_transcript::parse_stored_speaker_hints(&row.speaker_hints_json),
                );
                let deltas: Vec<StoredLiveTranscriptDelta> = row
                    .pending_delta_jsons
                    .iter()
                    .filter_map(|delta| serde_json::from_str(delta).ok())
                    .collect();
                let (mut words, mut speaker_hints) =
                    anlg_transcript::materialize_live_transcript(words, hints, &deltas);
                anlg_transcript::normalize_legacy_batch_channels(
                    &row.source,
                    &row.provider,
                    &mut words,
                    &mut speaker_hints,
                );
                BatchRefinementSource {
                    id: row.id,
                    started_at: row.started_at_ms as f64,
                    words,
                    speaker_hints,
                }
            })
            .collect();
        let number = |value: Option<f64>| (value.unwrap_or_default() + 0.).to_bits();
        let words: Vec<_> = transcripts
            .iter()
            .map(|source| {
                let mut words: Vec<_> = source.words.iter().collect();
                words.sort_by(|a, b| {
                    let start = |word: &StoredTranscriptWord| word.start_ms.unwrap_or_default();
                    start(a).total_cmp(&start(b))
                });
                let words: Vec<_> = words
                    .into_iter()
                    .map(|word| {
                        let text = word.text.as_deref().unwrap_or_default();
                        (
                            text.split_whitespace().collect::<Vec<_>>(),
                            number(word.start_ms),
                            number(word.end_ms),
                            number(word.channel),
                        )
                    })
                    .collect();
                (&source.id, number(Some(source.started_at)), words)
            })
            .collect();
        let names: Vec<_> = transcripts
            .iter()
            .flat_map(|source| &source.speaker_hints)
            .map(|hint| {
                let value = hint.value.to_string();
                (&hint.id, &hint.word_id, &hint.hint_type, value)
            })
            .collect();
        Self {
            original: Original {
                words: content_hash(&(words, &unreadable)),
                names: content_hash(&names),
            },
            readable: unreadable.is_empty(),
            transcripts,
        }
    }
}

pub(super) async fn current_words(services: &Services, session: &str) -> Result<u64> {
    let mut connection = services.db.pool().acquire().await.map_err(failure)?;
    let rows = anlg_db_app::load_session_batch_transcripts(&mut connection, session)
        .await
        .map_err(failure)?;
    Ok(Stored::read(rows).original.words)
}

fn original_words(runtime: &RuntimeHandle, session: &SessionId) -> OriginalWords {
    let session = session.0.clone();
    let words =
        runtime.submit(move |services| async move { current_words(&services, &session).await });
    async move { words?.receive().await }.boxed().shared()
}

fn names_readable(row: &anlg_db_app::BatchTranscriptRow) -> bool {
    let hints = serde_json::from_str::<Vec<Value>>(&row.speaker_hints_json);
    hints.is_ok_and(|hints| {
        hints.len() == anlg_transcript::parse_stored_speaker_hints(&row.speaker_hints_json).len()
    }) && serde_json::from_str::<Vec<Value>>(&row.words_json).is_ok_and(|stored| {
        let count = stored.len();
        let (words, _) = anlg_transcript::normalize_stored_transcript(&row.id, stored, Vec::new());
        words.len() == count
    }) && row
        .pending_delta_jsons
        .iter()
        .all(|delta| serde_json::from_str::<StoredLiveTranscriptDelta>(delta).is_ok())
}

async fn save_whole_session(
    pool: &sqlx::SqlitePool,
    session: SessionId,
    replacement: &Replacement,
    names: Names,
) -> Result<Option<Replaced>> {
    let session = session.0.to_string();
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(failure)?;
    let rows = anlg_db_app::load_session_batch_transcripts(&mut transaction, &session)
        .await
        .map_err(failure)?;
    let Stored {
        original,
        transcripts: previous,
        readable,
    } = Stored::read(rows);
    let expected_words = match &names {
        Names::Discard => None,
        Names::Carry { words } => Some(*words),
        Names::CarryAndLoseUnmatched(confirmed) => Some(confirmed.words),
    };
    if expected_words.is_some_and(|words| words != original.words) {
        let alive = anlg_db_app::session_is_alive(&mut transaction, &session)
            .await
            .map_err(failure)?;
        transaction.rollback().await.map_err(failure)?;
        return if alive {
            Ok(Some(Replaced::OriginalChanged))
        } else {
            Err(ServiceError::Cancelled)
        };
    }
    let refined = anlg_transcript::refine_batch_transcript(BatchRefinementRequest {
        words: replacement.words.clone(),
        hints: replacement.hints.clone(),
        promotion: BatchTranscriptPromotion::WholeSession,
        previous_transcripts: previous.clone(),
    });
    let BatchRefinementOutcome::Ready {
        words,
        mut speaker_hints,
        replace_session,
        replace_transcript_id,
        started_at: refined_started_at,
    } = refined
    else {
        transaction.rollback().await.map_err(failure)?;
        return Ok(None);
    };
    if !matches!(names, Names::Discard) {
        let carried = anlg_transcript::carry_manual_names(&previous, &words, &speaker_hints);
        let confirmed =
            matches!(&names, Names::CarryAndLoseUnmatched(confirmed) if *confirmed == original);
        if !confirmed && !(readable && carried.unmatched_human_ids.is_empty()) {
            transaction.rollback().await.map_err(failure)?;
            return Ok(Some(Replaced::NamesUnmatched {
                original,
                human_ids: carried.unmatched_human_ids,
            }));
        }
        speaker_hints.extend(carried.hints);
    }
    if !words.is_empty() {
        let insert = anlg_db_app::BatchTranscriptInsert {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.clone(),
            owner_user_id: String::new(),
            created_at: replacement
                .started_at
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            started_at_ms: refined_started_at
                .unwrap_or(replacement.started_at.timestamp_millis() as f64),
            memo: String::new(),
            provider: replacement.provider.clone(),
            model: replacement.model.clone(),
            words_json: anlg_transcript::serialize_batch_transcript_words(&words)
                .map_err(failure)?,
            speaker_hints_json: anlg_transcript::serialize_batch_transcript_hints(&speaker_hints)
                .map_err(failure)?,
        };
        let inserted = anlg_db_app::insert_batch_transcript(
            &mut transaction,
            &insert,
            &anlg_db_app::BatchTranscriptReplace {
                replace_session,
                replace_transcript_id,
            },
        )
        .await
        .map_err(failure)?;
        if !inserted {
            transaction.rollback().await.map_err(failure)?;
            return Err(ServiceError::Cancelled);
        }
    }
    let covered = mark_session_audio_archive_transcribed(
        &mut transaction,
        &session,
        replacement.audio_sha256.as_deref(),
    )
    .await?;
    if replace_session && covered {
        anlg_db_app::clear_incomplete_capture_markers(&mut transaction, &session)
            .await
            .map_err(failure)?;
        resend::clear_saved_audio(&mut transaction, &session).await?;
    }
    transaction.commit().await.map_err(failure)?;
    Ok(Some(Replaced::Saved))
}

async fn unmatched_people(
    services: &Services,
    session: &SessionId,
    human_ids: &[String],
) -> Result<Vec<UnmatchedPerson>> {
    let identity = speaker::load_self_identity(services).await?;
    let profile = services
        .executor
        .execute(
            format!("SELECT {} AS profile", speaker::PROFILE_SQL),
            vec![json!(session), json!(identity.human_id)],
        )
        .await
        .map_err(failure)?;
    let identity = match profile.first() {
        Some(row) => identity.with_profile(&row["profile"]),
        None => identity,
    };
    let mut people = Vec::new();
    for id in human_ids.iter().filter(|id| !id.is_empty()) {
        if identity.own_id() == Some(id) {
            people.push(UnmatchedPerson {
                name: identity.display_name().map(str::to_owned),
                is_self: true,
            });
            continue;
        }
        let human = speaker::load_human_identity(services, id.clone()).await?;
        people.push(UnmatchedPerson {
            name: human.name,
            is_self: false,
        });
    }
    Ok(people)
}

fn timing_source(response: &Response, channel: usize, start: f64) -> Option<&str> {
    let metadata = &response.metadata;
    metadata["timing_segments_by_channel"][channel]
        .as_array()
        .and_then(|segments| {
            segments.iter().rev().find(|segment| {
                segment["start"]
                    .as_f64()
                    .is_some_and(|offset| offset <= start)
            })
        })
        .and_then(|segment| segment["source"].as_str())
        .or_else(|| metadata["timing_sources_by_channel"][channel].as_str())
        .or_else(|| metadata["timing"]["source"].as_str())
        .or_else(|| metadata["timing_source"].as_str())
        .filter(|source| {
            matches!(
                *source,
                "provider_word" | "provider_segment_interpolated" | "synthetic_text"
            )
        })
}

fn stored_words(
    response: &Response,
    provider: &str,
) -> (Vec<StoredTranscriptWord>, Vec<StoredSpeakerHint>) {
    let mut words = Vec::new();
    let mut hints = Vec::new();
    for (index, channel) in response.results.channels.iter().enumerate() {
        let Some(alternative) = channel.alternatives.first() else {
            continue;
        };
        let transcript = alternative.transcript.as_str();
        let entries: Vec<(String, f64, f64, i32, Option<usize>)> = if alternative.words.is_empty() {
            let tokens: Vec<&str> = transcript.split_whitespace().collect();
            tokens
                .iter()
                .enumerate()
                .map(|(position, token)| {
                    let start = position as f64 * SYNTHETIC_TEXT_WORD_SECONDS;
                    (
                        (*token).to_owned(),
                        start,
                        start + SYNTHETIC_TEXT_WORD_SECONDS,
                        index as i32,
                        None,
                    )
                })
                .collect()
        } else {
            alternative
                .words
                .iter()
                .map(|word| {
                    (
                        word.punctuated_word
                            .clone()
                            .unwrap_or_else(|| word.word.clone()),
                        word.start,
                        word.end,
                        word.channel,
                        word.speaker,
                    )
                })
                .collect()
        };
        let fallback = if alternative.words.is_empty() {
            "synthetic_text"
        } else {
            "provider_word"
        };
        let texts = spaced(
            entries.iter().map(|entry| entry.0.as_str()).collect(),
            transcript,
        );
        for ((_, start, end, channel, speaker), text) in entries.into_iter().zip(texts) {
            let source = timing_source(response, index, start).unwrap_or(fallback);
            let id = uuid::Uuid::new_v4().to_string();
            if let Some(speaker) = speaker {
                hints.push(StoredSpeakerHint {
                    id: uuid::Uuid::new_v4().to_string(),
                    word_id: Some(id.clone()),
                    hint_type: "provider_speaker_index".into(),
                    value: json!(
                        json!({"provider": provider, "channel": channel, "speaker_index": speaker})
                            .to_string()
                    ),
                });
            }
            words.push(StoredTranscriptWord {
                id,
                text: Some(text),
                start_ms: Some((start * 1000.).round()),
                end_ms: Some((end * 1000.).round()),
                channel: Some(f64::from(channel)),
                speaker: None,
                metadata: Some(json!(json!({"timing": {"source": source}}).to_string())),
            });
        }
    }
    (words, hints)
}

fn spaced(words: Vec<&str>, transcript: &str) -> Vec<String> {
    let mut position = 0;
    words
        .into_iter()
        .enumerate()
        .map(|(index, word)| {
            let trimmed = word.trim();
            if trimmed.is_empty() {
                return word.to_owned();
            }
            let Some(found) = transcript[position..].find(trimmed).map(|at| at + position) else {
                return word.to_owned();
            };
            let prefix = if index == 0 {
                " "
            } else {
                &transcript[position..found]
            };
            position = found + trimmed.len();
            format!("{prefix}{trimmed}")
        })
        .collect()
}

pub async fn import_subtitle(
    runtime: &RuntimeHandle,
    session: SessionId,
    path: PathBuf,
) -> Result<usize> {
    let archive = session.clone();
    let audio_sha256 = runtime
        .submit(move |services| async move {
            sqlx::query_scalar::<_, String>(
                "SELECT sha256 FROM session_attachments WHERE id = 'session-audio:' || ? AND deleted_at IS NULL",
            )
            .bind(archive.0.as_ref())
            .fetch_optional(services.db.pool())
            .await
            .map_err(failure)
        })?
        .receive()
        .await?;
    let subtitle = tokio::task::spawn_blocking(move || {
        anlg_listener2_core::parse_subtitle_from_path(&path).map_err(failure)
    })
    .await
    .map_err(failure)??;
    let subtitle = serde_json::to_value(&subtitle).map_err(failure)?;
    let tokens = subtitle["tokens"].as_array().cloned().unwrap_or_default();
    if tokens.is_empty() {
        return Ok(0);
    }
    let transcript = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now();
    let created_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let words: Vec<Value> = tokens
        .iter()
        .map(|token| {
            json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "transcript_id": transcript,
                "text": token["text"],
                "start_ms": token["start_time"],
                "end_ms": token["end_time"],
                "channel": MIXED_CAPTURE as i64,
                "user_id": "",
                "created_at": created_at,
            })
        })
        .collect();
    let count = words.len();
    let words = serde_json::to_string(&words).map_err(failure)?;
    runtime
        .submit(move |services| async move {
            services.executor.execute_transaction(vec![statement(
                "INSERT INTO transcripts (id, workspace_id, owner_user_id, session_id, source, provider, model, language, started_at_ms, ended_at_ms, audio_attachment_id, memo, words_json, speaker_hints_json, metadata_json, created_at, updated_at, deleted_at)
                 SELECT ?, session.workspace_id, session.owner_user_id, session.id, 'subtitle_import', '', '', '', ?, NULL, '', '', ?, '[]', '{}', ?, ?, NULL
                 FROM sessions AS session WHERE session.id = ? AND session.deleted_at IS NULL AND (session.locked = 0 OR session.id IN (SELECT value FROM json_each(?)))",
                vec![json!(transcript), json!(now.timestamp_millis()), json!(words), json!(created_at), json!(created_at), json!(session), super::access::param()],
                Some(1),
            ), statement(
                MARK_ARCHIVE_TRANSCRIBED,
                vec![json!(session), json!(session), json!(audio_sha256)],
                None,
            )]).await.map_err(failure)?;
            Ok(count)
        })?
        .receive()
        .await
}

pub async fn delete_audio(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
) -> Result<()> {
    let id = session.0.to_string();
    let fence_sha = runtime
        .submit(move |services| async move {
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            anlg_db_app::tombstone_session_audio_attachment(
                &mut transaction,
                &format!("session-audio:{id}"),
                &id,
            )
            .await
            .map_err(failure)?;
            resend::clear_saved_audio(&mut transaction, &id).await?;
            transaction.commit().await.map_err(failure)?;
            anlg_db_app::get_session_audio_eviction_state(services.db.pool(), &id)
                .await
                .map(|state| state.map(|state| state.catalog_sha256))
                .map_err(failure)
        })?
        .receive()
        .await?;
    resend::discard_saved_audio(&session);
    if let Some(ref sha) = fence_sha {
        begin_session_audio_unlink(runtime, session.clone(), sha.clone()).await?;
    }
    tokio::task::spawn_blocking(move || {
        super::retention::unlink_all_session_audio(&directory).map(|_| ())
    })
    .await
    .map_err(failure)??;
    if let Some(sha) = fence_sha {
        finish_session_audio_unlink(runtime, session, sha).await?;
    }
    Ok(())
}

async fn delete_local_audio(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
    target_sha: Option<String>,
) -> Result<()> {
    if let Some(ref sha) = target_sha {
        begin_session_audio_unlink(runtime, session.clone(), sha.clone()).await?;
    }
    let unlink_sha = target_sha.clone();
    tokio::task::spawn_blocking(move || {
        super::retention::unlink_session_audio_version(&directory, unlink_sha.as_deref())
            .map(|_| ())
    })
    .await
    .map_err(failure)??;
    if let Some(sha) = target_sha {
        finish_session_audio_unlink(runtime, session, sha).await?;
    }
    Ok(())
}

async fn apply_retention(
    runtime: &RuntimeHandle,
    directory: PathBuf,
    session: SessionId,
) -> Result<bool> {
    let preferences = config::preferences(runtime).await?;
    if !matches!(
        Retention::from_setting(preferences.value("audio_retention")),
        Ok(Retention::Never)
    ) {
        return Ok(false);
    }
    let session_for_check = session.clone();
    let processed = runtime
        .submit(move |services| async move {
            let pool = services.db.pool();
            let untranscribed: bool = sqlx::query_scalar(HAS_UNTRANSCRIBED_AUDIO)
                .bind(session_for_check.0.as_ref())
                .fetch_one(pool)
                .await
                .map_err(failure)?;
            if untranscribed {
                return Ok(false);
            }
            anlg_db_app::session_audio_is_processed(pool, &session_for_check.0)
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    if !processed {
        return Ok(false);
    }
    let target_sha =
        resolve_session_audio_eviction_sha(runtime, directory.clone(), session.clone()).await?;
    if let Some(ref sha) = target_sha
        && !sha.is_empty()
    {
        let session_for_exempt = session.clone();
        let exempt_sha = runtime
            .submit(move |services| async move {
                anlg_db_app::get_session_audio_retention_exempt_sha(
                    services.db.pool(),
                    &session_for_exempt.0,
                )
                .await
                .map_err(failure)
            })?
            .receive()
            .await?;
        if exempt_sha.as_deref() == Some(sha.as_str()) {
            return Ok(false);
        }
    }
    delete_local_audio(runtime, directory, session, target_sha).await?;
    Ok(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Importing,
    Transcribing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Job {
    Running { phase: Phase, percentage: f64 },
    Failed(SharedString),
}

pub enum UploadEvent {
    AudioChanged(SessionId),
    Transcribed(SessionId),
}

enum Update {
    Phase(Phase),
    Progress(f64),
    AudioChanged,
    Warning(String),
    NamesUnmatched(UnmatchedNames),
    OriginalChanged,
}

type OriginalWords = Shared<BoxFuture<'static, Result<u64>>>;

#[derive(Clone)]
enum Request {
    Import,
    Retry { words: OriginalWords },
    Retranscribe { words: OriginalWords },
}

struct Run {
    id: u64,
    cancellation: CancellationToken,
    request: Request,
}

enum Slot {
    Running(Run),
    Deleting,
}

enum Interrupted {
    Running(u64),
    Finished(Result<()>),
}

enum Deletion {
    Pending,
    Undone(RuntimeHandle),
    Committed,
}

struct Abandoned {
    work: Interrupted,
    deletion: Deletion,
    request: Request,
}

enum JobEvent {
    Start(Run, Phase),
    Fail(SharedString),
    Update(u64, Update),
    Finish(u64, Result<()>),
    Stop,
    ClearFailed,
    Delete,
    Deleted,
}

#[derive(Default)]
pub struct Uploads {
    jobs: HashMap<SessionId, Job>,
    slots: HashMap<SessionId, Slot>,
    summaries: HashMap<SessionId, bool>,
    abandoned: HashMap<SessionId, Abandoned>,
    lookups: HashMap<SessionId, (Request, gpui::Task<()>)>,
    unmatched_names: HashMap<SessionId, UnmatchedNames>,
    retrying: HashSet<SessionId>,
    offers: HashMap<SessionId, gpui::Task<()>>,
    next_run: u64,
}

struct UploadsGlobal(Entity<Uploads>);
impl Global for UploadsGlobal {}

impl EventEmitter<UploadEvent> for Uploads {}

struct Host {
    runtime: RuntimeHandle,
    directory: PathBuf,
    activities: Activities,
    transcriber: Transcriber,
}

impl Host {
    fn new(runtime: &RuntimeHandle, session: &SessionId, cx: &App) -> Result<Self> {
        let services = cx
            .try_global::<MeetingServices>()
            .ok_or_else(|| failure("Meetings are still starting. Try again in a moment."))?;
        let transcriber = match cx.try_global::<TranscriberGlobal>() {
            Some(global) => global.0.clone(),
            None => provider_transcriber(
                cx.try_global::<ProviderServices>()
                    .ok_or_else(|| failure(NO_PROVIDER))?
                    .clone(),
            ),
        };
        Ok(Self {
            runtime: runtime.clone(),
            directory: session_directory(&services.vault, session)?,
            activities: services.capture.activities.clone(),
            transcriber,
        })
    }
}

impl Uploads {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<UploadsGlobal>() {
            return global.0.clone();
        }
        let uploads = cx.new(|_| Self::default());
        cx.set_global(UploadsGlobal(uploads.clone()));
        uploads
    }

    pub fn job(&self, session: &SessionId) -> Option<&Job> {
        self.jobs.get(session)
    }

    pub fn running(&self, session: &SessionId) -> bool {
        matches!(self.slots.get(session), Some(Slot::Running(_)))
    }

    pub fn deleting(&self, session: &SessionId) -> bool {
        matches!(self.slots.get(session), Some(Slot::Deleting))
    }

    pub fn claim_summary(&mut self, session: &SessionId) -> Option<bool> {
        self.summaries.remove(session)
    }

    pub fn capture_transcribed(&mut self, session: SessionId, cx: &mut Context<Self>) {
        self.transcribed(session, true, cx);
    }

    fn transcribed(&mut self, session: SessionId, if_empty: bool, cx: &mut Context<Self>) {
        self.summaries.insert(session.clone(), if_empty);
        self.unmatched_names.remove(&session);
        self.offers.remove(&session);
        toasts::dismiss(&retry_toast_id(&session), cx);
        cx.emit(UploadEvent::Transcribed(session));
    }

    pub fn stop(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        self.transition(session, JobEvent::Stop, cx);
        resend::stopped(session);
    }

    pub fn abandon(&mut self, sessions: &[SessionId], cx: &mut Context<Self>) {
        for session in sessions {
            self.retrying.remove(session);
            self.offers.remove(session);
            let lookup = self.lookups.remove(session);
            let work = match self.slots.get(session) {
                Some(Slot::Running(run)) => {
                    Some((run.request.clone(), Interrupted::Running(run.id)))
                }
                _ if self.abandoned.contains_key(session) => None,
                _ => lookup.map(|(request, _)| {
                    let work = Interrupted::Finished(Err(ServiceError::Cancelled));
                    (request, work)
                }),
            };
            if let Some((request, work)) = work {
                self.transition(session, JobEvent::Stop, cx);
                let abandoned = Abandoned {
                    work,
                    deletion: Deletion::Pending,
                    request,
                };
                self.abandoned.insert(session.clone(), abandoned);
            } else if let Some(abandoned) = self.abandoned.get_mut(session) {
                abandoned.deletion = Deletion::Pending;
            }
        }
    }

    pub fn resume(&mut self, runtime: &RuntimeHandle, session: &SessionId, cx: &mut Context<Self>) {
        self.settle(session, Deletion::Undone(runtime.clone()), cx);
    }

    pub fn forget(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        self.unmatched_names.remove(session);
        self.settle(session, Deletion::Committed, cx);
    }

    fn settle(&mut self, session: &SessionId, deletion: Deletion, cx: &mut Context<Self>) {
        let Some(abandoned) = self.abandoned.remove(session) else {
            return;
        };
        if matches!(deletion, Deletion::Undone(_)) {
            self.retried(session, cx);
        }
        match (abandoned.work, deletion) {
            (Interrupted::Finished(_), Deletion::Committed) => {}
            (Interrupted::Finished(Ok(())), Deletion::Undone(_)) => {
                self.transcribed(session.clone(), true, cx)
            }
            (Interrupted::Finished(Err(ServiceError::Cancelled)), Deletion::Undone(runtime)) => {
                if !resend::unstored(session, resend::SAVED_AUDIO)
                    && !self.unmatched_names.contains_key(session)
                {
                    self.restart(&runtime, session.clone(), abandoned.request, cx)
                }
            }
            (Interrupted::Finished(Err(error)), Deletion::Undone(_)) => {
                let failed = JobEvent::Fail(message(&error).into());
                self.transition(session, failed, cx);
            }
            (work, deletion) => {
                if matches!(deletion, Deletion::Undone(_))
                    && !resend::unstored(session, resend::SAVED_AUDIO)
                {
                    self.restarting(session, cx);
                }
                let abandoned = Abandoned {
                    work,
                    deletion,
                    request: abandoned.request,
                };
                self.abandoned.insert(session.clone(), abandoned);
            }
        }
    }

    pub fn clear_failed(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        self.transition(session, JobEvent::ClearFailed, cx);
    }

    fn transition(&mut self, session: &SessionId, event: JobEvent, cx: &mut Context<Self>) -> bool {
        match (self.slots.get(session), event) {
            (None, JobEvent::Start(run, phase)) => {
                self.slots.insert(session.clone(), Slot::Running(run));
                let percentage = 0.;
                self.jobs
                    .insert(session.clone(), Job::Running { phase, percentage });
            }
            (None, JobEvent::Fail(message)) => {
                self.jobs.insert(session.clone(), Job::Failed(message));
            }
            (None, JobEvent::Delete) => {
                self.slots.insert(session.clone(), Slot::Deleting);
            }
            (Some(Slot::Deleting), JobEvent::Deleted) => {
                self.slots.remove(session);
            }
            (Some(Slot::Running(run)), JobEvent::Stop) => {
                run.cancellation.cancel();
                self.slots.remove(session);
                self.jobs.remove(session);
            }
            (Some(Slot::Running(run)), JobEvent::Update(id, update)) if run.id == id => {
                if let Some(Job::Running { phase, percentage }) = self.jobs.get_mut(session) {
                    match update {
                        Update::Phase(next) => (*phase, *percentage) = (next, 0.),
                        Update::Progress(next) => *percentage = next.clamp(0., 1.),
                        Update::AudioChanged
                        | Update::Warning(_)
                        | Update::NamesUnmatched(_)
                        | Update::OriginalChanged => {}
                    }
                }
            }
            (Some(Slot::Running(run)), JobEvent::Finish(id, result)) if run.id == id => {
                self.jobs.remove(session);
                match result {
                    Ok(()) => self.transcribed(session.clone(), true, cx),
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => {
                        let message = SharedString::from(message(&error));
                        if !matches!(run.request, Request::Import) {
                            let title = crate::i18n::t_resolved("Re-transcription failed", cx);
                            let (detail, _) = crate::i18n::service_error(&error, cx);
                            toasts::show(
                                toasts::Toast::error(title.text)
                                    .locale(title.locale)
                                    .id(format!("transcript-regenerate-failed-{}", session.0))
                                    .description(detail),
                                cx,
                            );
                        }
                        self.jobs.insert(session.clone(), Job::Failed(message));
                    }
                }
                self.slots.remove(session);
            }
            (None, JobEvent::Finish(_, Ok(()))) => self.transcribed(session.clone(), true, cx),
            (_, JobEvent::ClearFailed) if matches!(self.job(session), Some(Job::Failed(_))) => {
                self.jobs.remove(session);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    pub fn upload_audio(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        self.pick(runtime, session, true, cx);
    }

    pub fn upload_transcript(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        self.pick(runtime, session, false, cx);
    }

    fn pick(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        audio: bool,
        cx: &mut Context<Self>,
    ) {
        let (label, extensions, prompt) = if audio {
            ("Audio", &AUDIO_EXTENSIONS[..], "Upload Audio")
        } else {
            (
                "Transcript",
                &TRANSCRIPT_EXTENSIONS[..],
                "Upload Transcript",
            )
        };
        let request = Picker {
            directory: false,
            initial_directory: std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join("Downloads")),
            filters: vec![FileFilter {
                label: label.into(),
                extensions: extensions
                    .iter()
                    .map(|extension| (*extension).into())
                    .collect(),
            }],
            prompt: prompt.into(),
        };
        let picked = files(cx).pick(request, cx);
        let runtime = runtime.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if audio {
                    this.import(&runtime, session, path, false, cx);
                } else {
                    this.import_transcript(&runtime, session, path, cx);
                }
            });
        })
        .detach();
    }

    pub fn drop_audio(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.import(runtime, session, path, true, cx);
    }

    fn import(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        source: PathBuf,
        dropped: bool,
        cx: &mut Context<Self>,
    ) {
        if !is_audio(&source) && !(dropped && extension(&source) == "qta")
            || self.retrying(&session)
        {
            return;
        }
        self.unmatched_names.remove(&session);
        self.start(
            runtime,
            session,
            Phase::Importing,
            Request::Import,
            cx,
            move |host, session, updates, cancellation| {
                Box::pin(async move {
                    let _lease = host.activities.acquire(session.clone())?;
                    let source_metadata = read_source_metadata(source.clone()).await;
                    let progress = updates.clone();
                    let audio = import_audio(
                        &host.runtime,
                        host.directory.clone(),
                        session.clone(),
                        source,
                        Arc::new(move |percentage| {
                            let _ = progress.unbounded_send(Update::Progress(percentage));
                        }),
                    )
                    .await?;
                    date_note(
                        &host.runtime,
                        session.clone(),
                        source_metadata,
                        Some(audio.clone()),
                        dropped,
                    )
                    .await;
                    let _ = updates.unbounded_send(Update::AudioChanged);
                    crate::telemetry::track("file_uploaded", &[("file_type", json!("audio"))]);
                    let _ = updates.unbounded_send(Update::Phase(Phase::Transcribing));
                    transcribe_and_retain(
                        &host,
                        session,
                        audio,
                        updates,
                        cancellation,
                        Names::Discard,
                    )
                    .await
                })
            },
        );
    }

    pub fn retranscribe(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.retrying(&session) || self.unmatched_names.contains_key(&session) {
            return;
        }
        let Some(services) = cx.try_global::<MeetingServices>() else {
            return;
        };
        let Ok(audio) = services.capture.audio_path(session.clone()) else {
            return;
        };
        let request = Request::Retranscribe {
            words: original_words(runtime, &session),
        };
        let pending = request.clone();
        let (runtime, id) = (runtime.clone(), session.clone());
        let lookup = cx.spawn(async move |this, cx| {
            let audio = audio.await.ok().and_then(Result::ok);
            let _ = this.update(cx, |this, cx| {
                this.found_audio(&runtime, id, audio, None, request, cx)
            });
        });
        self.lookups.insert(session, (pending, lookup));
    }

    pub fn unmatched_names(&self, session: &SessionId) -> Option<&[UnmatchedPerson]> {
        self.unmatched_names
            .get(session)
            .filter(|_| !self.slots.contains_key(session))
            .map(|unmatched| unmatched.people.as_slice())
    }

    pub fn keep_original(
        &mut self,
        runtime: &RuntimeHandle,
        session: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.unmatched_names(session).is_some() {
            self.unmatched_names.remove(session);
            resend::answered_saved_audio(runtime, session);
            let offer = retry_toast_id(session);
            if toasts::is_showing(&offer, cx) {
                toasts::dismiss(&offer, cx);
                self.offer_retry(runtime, session.clone(), cx);
            }
            self.clear_failed(session, cx);
            cx.notify();
        }
    }

    pub fn replace_original(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        if note_access(&session, cx) != NoteAccess::Open || self.unmatched_names(&session).is_none()
        {
            return;
        }
        let Some(unmatched) = self.unmatched_names.get(&session).cloned() else {
            return;
        };
        let request = Request::Retranscribe {
            words: futures::future::ready(Ok(unmatched.original.words))
                .boxed()
                .shared(),
        };
        self.start(
            runtime,
            session,
            Phase::Transcribing,
            request,
            cx,
            move |host, session, updates, cancellation| {
                Box::pin(async move {
                    let _lease = host.activities.acquire(session.clone())?;
                    if cancellation.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    let names = Names::CarryAndLoseUnmatched(unmatched.original);
                    replace_and_retain(&host, session, unmatched.replacement, names, updates).await
                })
            },
        );
    }

    pub fn offer_retry(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.retrying(&session) || self.running(&session) {
            return;
        }
        let (runtime, id) = (runtime.clone(), session.clone());
        let offer = cx.spawn(async move |this, cx| {
            if crate::log_err!(resend::waiting(&runtime, &session).await) != Some(true) {
                if crate::log_err!(resend::interrupted(&runtime, &session).await) == Some(true) {
                    let _ = this.update(cx, |this, cx| {
                        if crate::application::lock::recovering(&session, cx) {
                            this.restarting(&session, cx);
                        }
                    });
                }
                return;
            }
            let uploads = this.clone();
            let _ = this.update(cx, |_, cx| {
                let title = crate::i18n::t_resolved(RETRY_TITLE, cx);
                let id = retry_toast_id(&session);
                toasts::show(
                    toasts::Toast::warning(title.text)
                        .locale(title.locale)
                        .id(id)
                        .description(crate::i18n::t(RETRY_DESCRIPTION, cx))
                        .localized_action(crate::i18n::t_resolved("Retry", cx), move |_, cx| {
                            let _ = uploads.update(cx, |uploads, cx| {
                                uploads.retry(&runtime, session.clone(), cx)
                            });
                        }),
                    cx,
                );
            });
        });
        self.offers.insert(id, offer);
    }

    pub fn retry(&mut self, runtime: &RuntimeHandle, session: SessionId, cx: &mut Context<Self>) {
        if self.running(&session) || self.retrying(&session) {
            return;
        }
        if note_access(&session, cx) == NoteAccess::Locked {
            let title = crate::i18n::t_resolved("Note is Locked", cx);
            toasts::show(toasts::Toast::info(title.text).locale(title.locale), cx);
            self.offer_retry(runtime, session, cx);
            return;
        }
        if self.unmatched_names.contains_key(&session) {
            self.offer_retry(runtime, session, cx);
            return;
        }
        self.restarting(&session, cx);
        self.abandoned.remove(&session);
        self.lookups.remove(&session);
        self.offers.remove(&session);
        toasts::dismiss(&retry_toast_id(&session), cx);
        crate::application::lock::stop_recovery(&session, cx);
        let released = resend::release(runtime, &session);
        let runtime = runtime.clone();
        cx.spawn(async move |this, cx| {
            let released = async { released?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                if !this.retrying.contains(&session) {
                    return;
                }
                this.retried(&session, cx);
                match released {
                    Ok(Some(_)) if note_access(&session, cx) != NoteAccess::Open => {
                        this.ask_again(&runtime, session, cx)
                    }
                    Ok(Some(resend::Retry::SavedAudio { words: Err(_) })) => {
                        this.ask_again(&runtime, session, cx)
                    }
                    Ok(Some(resend::Retry::SavedAudio { words })) => {
                        let words = futures::future::ready(words).boxed().shared();
                        this.restart(&runtime, session, Request::Retry { words }, cx)
                    }
                    Ok(Some(resend::Retry::Capture)) => {
                        crate::application::lock::resume_deferred_recovery(session.clone(), cx);
                        if !crate::application::lock::recovering(&session, cx) {
                            return;
                        }
                        this.restarting(&session, cx);
                        let title = crate::i18n::t_resolved("Transcribing…", cx);
                        toasts::show(
                            toasts::Toast::info(title.text)
                                .locale(title.locale)
                                .id(retry_toast_id(&session)),
                            cx,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let (text, locale) = crate::i18n::service_error(&error, cx);
                        toasts::localized_error((text, locale), cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn ask_again(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        resend::retry_interrupted(&session);
        resend::hold(runtime, &session);
        self.retried(&session, cx);
        self.offer_retry(runtime, session, cx);
    }

    pub fn retrying(&self, session: &SessionId) -> bool {
        self.retrying.contains(session)
    }

    fn restarting(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        if self.retrying.insert(session.clone()) {
            cx.notify();
        }
    }

    pub fn retried(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        if self.retrying.remove(session) {
            cx.notify();
        }
    }

    fn restart(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        request: Request,
        cx: &mut Context<Self>,
    ) {
        let Some(services) = cx.try_global::<MeetingServices>() else {
            return;
        };
        let capture = services.capture.clone();
        self.restarting(&session, cx);
        let pending = request.clone();
        let (runtime, id) = (runtime.clone(), session.clone());
        let lookup = cx.spawn(async move |this, cx| {
            let audio = async {
                let activity = capture.activities.acquire_for_recovery(&id).await?;
                loop {
                    match capture.audio_path(id.clone()) {
                        Ok(audio) => break Ok((activity, audio)),
                        Err(ServiceError::Closed) => break Err(ServiceError::Closed),
                        Err(_) => {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(50))
                                .await
                        }
                    }
                }
            }
            .await;
            let Ok((activity, audio)) = audio else {
                let _ = this.update(cx, |this, cx| this.ask_again(&runtime, id, cx));
                return;
            };
            let audio = audio.await.ok().and_then(Result::ok);
            let _ = this.update(cx, |this, cx| {
                this.found_audio(&runtime, id, audio, Some(activity), request, cx)
            });
        });
        self.lookups.insert(session, (pending, lookup));
    }

    fn found_audio(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        audio: Option<PathBuf>,
        activity: Option<Activity>,
        request: Request,
        cx: &mut Context<Self>,
    ) {
        self.lookups.remove(&session);
        self.retried(&session, cx);
        let Some(audio) = audio else {
            resend::retry_ended(&session);
            let message = crate::i18n::t_resolved(MISSING_RECORDING, cx);
            toasts::show(
                toasts::Toast::error(message.text)
                    .locale(message.locale)
                    .id(format!("transcript-regenerate-audio-missing-{}", session.0)),
                cx,
            );
            return;
        };
        self.start(
            runtime,
            session,
            Phase::Transcribing,
            request.clone(),
            cx,
            move |host, session, updates, cancellation| {
                Box::pin(async move {
                    let _lease = match activity {
                        Some(activity) => {
                            catalog_missing_audio(&host, session.clone()).await;
                            activity
                        }
                        None => host.activities.acquire(session.clone())?,
                    };
                    let names = match request {
                        Request::Import => Names::Discard,
                        Request::Retry { words } | Request::Retranscribe { words } => {
                            Names::Carry {
                                words: words.await?,
                            }
                        }
                    };
                    transcribe_and_retain(&host, session, audio, updates, cancellation, names).await
                })
            },
        );
    }

    fn start(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        phase: Phase,
        request: Request,
        cx: &mut Context<Self>,
        work: impl FnOnce(
            Host,
            SessionId,
            mpsc::UnboundedSender<Update>,
            CancellationToken,
        ) -> BoxFuture<'static, Result<()>>
        + Send
        + 'static,
    ) {
        let host = match Host::new(runtime, &session, cx) {
            Ok(host) => host,
            Err(error) => {
                self.transition(&session, JobEvent::Fail(error.to_string().into()), cx);
                return;
            }
        };
        self.next_run += 1;
        let id = self.next_run;
        let cancellation = CancellationToken::new();
        let run = Run {
            id,
            cancellation: cancellation.clone(),
            request,
        };
        if !self.transition(&session, JobEvent::Start(run, phase), cx) {
            return;
        }
        self.lookups.remove(&session);
        self.offers.remove(&session);
        toasts::dismiss(&retry_toast_id(&session), cx);
        let (updates, mut received) = mpsc::unbounded();
        let job_session = session.clone();
        let reply = runtime.service(move |_| work(host, job_session, updates, cancellation));
        cx.spawn(async move |this, cx| {
            while let Some(update) = received.next().await {
                let _ = this.update(cx, |this, cx| match update {
                    Update::AudioChanged => cx.emit(UploadEvent::AudioChanged(session.clone())),
                    Update::Warning(description) => {
                        let title =
                            crate::i18n::t_resolved("Using a batch transcription provider", cx);
                        toasts::show(
                            toasts::Toast::warning(title.text)
                                .locale(title.locale)
                                .description(description),
                            cx,
                        )
                    }
                    Update::NamesUnmatched(unmatched) if this.expects(&session, id) => {
                        if this
                            .unmatched_names
                            .insert(session.clone(), unmatched)
                            .is_some()
                        {
                            original_changed(cx);
                        }
                    }
                    Update::OriginalChanged if this.expects(&session, id) => {
                        this.unmatched_names.remove(&session);
                    }
                    Update::NamesUnmatched(_) | Update::OriginalChanged => {}
                    Update::Phase(_) | Update::Progress(_) => {
                        this.transition(&session, JobEvent::Update(id, update), cx);
                    }
                });
            }
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| this.finish(&session, id, result, cx));
        })
        .detach();
    }

    fn expects(&self, session: &SessionId, id: u64) -> bool {
        matches!(self.slots.get(session), Some(Slot::Running(run)) if run.id == id)
            || self.abandoned.get(session).is_some_and(|abandoned| {
                matches!(abandoned.work, Interrupted::Running(run) if run == id)
                    && !matches!(abandoned.deletion, Deletion::Committed)
            })
    }

    fn finish(&mut self, session: &SessionId, id: u64, result: Result<()>, cx: &mut Context<Self>) {
        cx.emit(UploadEvent::AudioChanged(session.clone()));
        match self.abandoned.remove(session) {
            Some(Abandoned {
                work: Interrupted::Running(run),
                deletion,
                request,
            }) if run == id => {
                let work = Interrupted::Finished(result);
                let pending = Abandoned {
                    work,
                    deletion: Deletion::Pending,
                    request,
                };
                self.abandoned.insert(session.clone(), pending);
                self.settle(session, deletion, cx);
            }
            Some(abandoned) => {
                let undone = matches!(abandoned.deletion, Deletion::Undone(_));
                self.abandoned.insert(session.clone(), abandoned);
                if undone {
                    self.transition(session, JobEvent::Finish(id, result), cx);
                }
            }
            None => {
                self.transition(session, JobEvent::Finish(id, result), cx);
            }
        }
    }

    fn import_transcript(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !is_transcript(&path) || self.slots.contains_key(&session) || self.retrying(&session) {
            return;
        }
        let reply = {
            let runtime_copy = runtime.clone();
            let session = session.clone();
            runtime.service(
                move |_| async move { import_subtitle(&runtime_copy, session, path).await },
            )
        };
        cx.spawn(async move |this, cx| {
            let Ok(reply) = reply else {
                return;
            };
            if let Ok(cues) = reply.receive().await
                && cues > 0
            {
                crate::telemetry::track(
                    "file_uploaded",
                    &[
                        ("file_type", json!("transcript")),
                        ("token_count", json!(cues)),
                    ],
                );
                let _ = this.update(cx, |this, cx| this.transcribed(session, false, cx));
            }
        })
        .detach();
    }

    pub fn delete_recording(
        &mut self,
        runtime: &RuntimeHandle,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Ok(host) = Host::new(runtime, &session, cx) else {
            return;
        };
        if !self.transition(&session, JobEvent::Delete, cx) {
            return;
        }
        if let Some(services) = cx.try_global::<MeetingServices>() {
            let playing = services.playback.snapshot().path;
            if playing.as_ref().and_then(|path| path.parent()) == Some(host.directory.as_path()) {
                let _ = services.playback.send(Command::Stop);
            }
        }
        let id = session.clone();
        let reply = runtime.service(move |_| async move {
            let _lease = host.activities.acquire(id.clone())?;
            let _audio_guard = host.activities.lock_session_audio(id.0.as_ref()).await;
            delete_audio(&host.runtime, host.directory, id).await
        });
        cx.spawn(async move |this, cx| {
            if let Ok(reply) = reply {
                let _ = reply.receive().await;
            }
            let _ = this.update(cx, |this, cx| {
                this.transition(&session, JobEvent::Deleted, cx);
                cx.emit(UploadEvent::AudioChanged(session));
            });
        })
        .detach();
    }

    pub fn show_audio(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let Some(services) = cx.try_global::<MeetingServices>() else {
            return;
        };
        let Ok(audio) = services.capture.audio_path(session) else {
            return;
        };
        cx.spawn(async move |_, cx| {
            let Some(folder) = audio
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|path| path.parent().map(Path::to_path_buf))
            else {
                return;
            };
            cx.update(|cx| files(cx).open_folder(&folder, cx));
        })
        .detach();
    }
}

pub fn audio_drop_target(
    content: gpui::AnyElement,
    colors: Theme,
    runtime: RuntimeHandle,
    session: SessionId,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let active = window.use_keyed_state("audio-drop-target", cx, |_, _| false);
    let over = *active.read(cx) && cx.has_active_drag();
    let hover = active.clone();
    div()
        .id("audio-drop-target")
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .on_drag_move::<ExternalPaths>(move |event, _, cx| {
            let inside = event.bounds.contains(&event.event.position)
                && single_audio(event.drag(cx)).is_some();
            hover.update(cx, |value, cx| {
                if *value != inside {
                    *value = inside;
                    cx.notify();
                }
            });
        })
        .can_drop(|value, _, _| {
            value
                .downcast_ref::<ExternalPaths>()
                .and_then(single_audio)
                .is_some()
        })
        .on_drop(move |paths: &ExternalPaths, _, cx| {
            active.update(cx, |value, cx| {
                *value = false;
                cx.notify();
            });
            if let Some(path) = single_audio(paths) {
                let uploads = Uploads::global(cx);
                uploads.update(cx, |uploads, cx| {
                    uploads.drop_audio(&runtime, session.clone(), path, cx)
                });
            }
        })
        .child(content)
        .when(over, |view| view.child(drop_overlay(colors)))
}

fn drop_overlay(colors: Theme) -> impl IntoElement {
    let formats = AUDIO_EXTENSIONS.map(str::to_uppercase);
    let (last, rest) = formats.split_last().unwrap_or((&formats[0], &[]));
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .border_1()
        .border_dashed()
        .border_color(colors.border.opacity(0.7))
        .bg(colors.background)
        .text_color(colors.muted_foreground)
        .child(
            canvas(
                |_, _, _| {},
                |bounds, _, window, _| {
                    let step = 18.;
                    let (width, height) =
                        (f32::from(bounds.size.width), f32::from(bounds.size.height));
                    let offset = |extent: f32| (extent / 2.) % step - step / 2.;
                    let mut y = offset(height) + step / 2.;
                    while y < height {
                        let mut x = offset(width) + step / 2.;
                        while x < width {
                            window.paint_quad(radius::pill_fill(
                                Bounds::new(
                                    bounds.origin + point(px(x - 1.), px(y - 1.)),
                                    size(px(2.), px(2.)),
                                ),
                                rgba(0x71717a57),
                            ));
                            x += step;
                        }
                        y += step;
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
        .child(
            div()
                .relative()
                .flex()
                .items_center()
                .gap_3()
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.border.opacity(0.7))
                .bg(colors.card.opacity(0.95))
                .px_4()
                .py_3()
                .shadow_sm()
                .text_color(colors.foreground)
                .child(
                    svg()
                        .path("meeting/AudioWaveformIcon.svg")
                        .size_5()
                        .flex_shrink_0()
                        .text_color(colors.muted_foreground),
                )
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_sm()
                                .font(crate::ui::theme::heading_font())
                                .child("Drop to upload and transcribe audio"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(format!("{}, or {last} audio", rest.join(", "))),
                        ),
                ),
        )
}

fn original_changed(cx: &mut App) {
    let message = crate::i18n::t_resolved(CHANGED_TRANSCRIPT, cx);
    toasts::show(toasts::Toast::info(message.text).locale(message.locale), cx);
}

async fn transcribe_and_retain(
    host: &Host,
    session: SessionId,
    audio: PathBuf,
    updates: mpsc::UnboundedSender<Update>,
    cancellation: CancellationToken,
    names: Names,
) -> Result<()> {
    let (progress, warnings) = (updates.clone(), updates.clone());
    let requested = request_replacement(
        session.clone(),
        audio,
        host.transcriber.clone(),
        Arc::new(move |percentage| {
            let _ = progress.unbounded_send(Update::Progress(percentage));
        }),
        Arc::new(move |description| {
            let _ = warnings.unbounded_send(Update::Warning(description));
        }),
        cancellation,
    )
    .await;
    let replacement = match requested {
        Ok(replacement) => Arc::new(replacement),
        Err(error) => {
            if !matches!(error, ServiceError::Cancelled) {
                resend::settle(&host.runtime, &session, resend::SAVED_AUDIO);
            }
            return Err(error);
        }
    };
    replace_and_retain(host, session, replacement, names, updates).await
}

async fn replace_and_retain(
    host: &Host,
    session: SessionId,
    replacement: Arc<Replacement>,
    names: Names,
    updates: mpsc::UnboundedSender<Update>,
) -> Result<()> {
    let replaced =
        replace_transcript(&host.runtime, session.clone(), replacement.clone(), names).await;
    if !matches!(replaced, Err(ServiceError::Cancelled)) {
        resend::settle(&host.runtime, &session, resend::SAVED_AUDIO);
    }
    match replaced? {
        Replaced::Saved => {}
        Replaced::NamesUnmatched {
            original,
            human_ids,
        } => {
            let id = session.clone();
            let people = host
                .runtime
                .submit(move |services| async move {
                    unmatched_people(&services, &id, &human_ids).await
                })?
                .receive()
                .await?;
            let _ = updates.unbounded_send(Update::NamesUnmatched(UnmatchedNames {
                replacement,
                original,
                people,
            }));
            return Err(ServiceError::Cancelled);
        }
        Replaced::OriginalChanged => {
            let _ = updates.unbounded_send(Update::OriginalChanged);
            return Err(failure(CHANGED_TRANSCRIPT));
        }
    }
    let _audio_guard = host.activities.lock_session_audio(session.0.as_ref()).await;
    if apply_retention(&host.runtime, host.directory.clone(), session)
        .await
        .unwrap_or(false)
    {
        let _ = updates.unbounded_send(Update::AudioChanged);
    }
    Ok(())
}

async fn catalog_missing_audio(host: &Host, session: SessionId) {
    let id = session.0.clone();
    let cataloged = async {
        host.runtime
            .submit(move |services| async move {
                sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM session_attachments WHERE id = 'session-audio:' || ? AND deleted_at IS NULL)")
                    .bind(id.as_ref())
                    .fetch_one(services.db.pool())
                    .await
                    .map_err(failure)
            })?
            .receive()
            .await
    }
    .await;
    if crate::log_err!(cataloged) == Some(false) {
        crate::log_err!(
            catalog_session_audio(&host.runtime, host.directory.clone(), session).await
        );
    }
}

fn message(error: &ServiceError) -> String {
    match error {
        ServiceError::Failed(message) => message.to_string(),
        error => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop_runtime::Profile;
    use owhisper_interface::batch::{Alternatives, Channel, Results, Word};

    struct Fixture {
        runtime: RuntimeHandle,
        session: SessionId,
        directory: PathBuf,
    }

    impl Fixture {
        async fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("anarlog-upload-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&directory).unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.join("db.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let session = runtime
                .create_note("Upload fixture".into())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .summary
                .id;
            Self {
                runtime,
                session,
                directory,
            }
        }

        async fn rows(&self, sql: &str) -> Vec<Value> {
            let session = self.session.clone();
            let sql = sql.to_owned();
            self.runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql, vec![json!(session)])
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap()
        }

        fn audio_directory(&self) -> PathBuf {
            self.directory
                .join("vault")
                .join("sessions")
                .join(self.session.0.as_ref())
        }

        fn wav(&self) -> PathBuf {
            let path = self.directory.join("meeting.wav");
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&path, spec).unwrap();
            for sample in 0..16_000 {
                writer
                    .write_sample(((sample % 100) as i16 - 50) * 100)
                    .unwrap();
            }
            writer.finalize().unwrap();
            path
        }
    }

    fn fake(text: &[&str]) -> Transcriber {
        let words: Vec<Word> = text
            .iter()
            .enumerate()
            .map(|(index, text)| Word {
                word: text.to_lowercase(),
                start: index as f64 * 0.5,
                end: index as f64 * 0.5 + 0.4,
                confidence: 1.,
                channel: 0,
                speaker: Some(index % 2),
                punctuated_word: Some((*text).into()),
            })
            .collect();
        let transcript = text.join(" ");
        Arc::new(
            move |_: SessionId,
                  _: PathBuf,
                  progress: Progress,
                  _: Warn,
                  _: CancellationToken|
                  -> BoxFuture<'static, Result<Transcription>> {
                let response = Response {
                    metadata: json!({}),
                    results: Results {
                        channels: vec![Channel {
                            alternatives: vec![Alternatives {
                                transcript: transcript.clone(),
                                confidence: 1.,
                                words: words.clone(),
                            }],
                        }],
                    },
                };
                progress(0.5);
                Box::pin(async move {
                    Ok(Transcription {
                        response,
                        provider: "deepgram".into(),
                        model: "nova-3".into(),
                        coverage: None,
                    })
                })
            },
        )
    }

    fn quiet() -> Progress {
        Arc::new(|_| {})
    }

    #[tokio::test]
    async fn uploaded_audio_is_imported_catalogued_and_its_transcript_replaces_the_session() {
        let fixture = Fixture::new().await;
        let session = fixture.session.clone();
        let words = json!([{"id": "old", "text": " Old words here", "start_ms": 0, "end_ms": 400, "channel": 0}]).to_string();
        fixture.runtime.submit(move |services| async move {
            services.executor.execute("INSERT INTO transcripts (id, session_id, started_at_ms, words_json) VALUES ('old', ?, 0, ?)".into(), vec![json!(session), json!(words)]).await.map_err(failure)?;
            Ok(())
        }).unwrap().receive().await.unwrap();

        let audio = import_audio(
            &fixture.runtime,
            fixture.audio_directory(),
            fixture.session.clone(),
            fixture.wav(),
            quiet(),
        )
        .await
        .unwrap();
        assert_eq!(audio, fixture.audio_directory().join("audio.mp3"));
        assert!(audio.is_file());
        let attachments = fixture.rows("SELECT id FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio' AND deleted_at IS NULL").await;
        assert_eq!(attachments.len(), 1);

        transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            audio,
            fake(&["Hello", "there.", "Goodbye", "now."]),
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let transcripts = fixture.rows("SELECT id, provider, words_json, speaker_hints_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL").await;
        assert_eq!(
            transcripts.len(),
            1,
            "the new transcript replaces the session's old one"
        );
        assert_eq!(transcripts[0]["provider"], "deepgram");
        let words: Vec<Value> =
            serde_json::from_str(transcripts[0]["words_json"].as_str().unwrap()).unwrap();
        let text: String = words
            .iter()
            .map(|word| word["text"].as_str().unwrap())
            .collect();
        assert_eq!(text, " Hello there. Goodbye now.");
        assert_eq!(words[1]["start_ms"], 500);
        let hints: Vec<Value> =
            serde_json::from_str(transcripts[0]["speaker_hints_json"].as_str().unwrap()).unwrap();
        assert_eq!(hints.len(), 4);
        assert_eq!(hints[1]["type"], "provider_speaker_index");

        let silent: Transcriber = Arc::new(
            |_: SessionId,
             _: PathBuf,
             _: Progress,
             _: Warn,
             _: CancellationToken|
             -> BoxFuture<'static, Result<Transcription>> {
                Box::pin(async {
                    Ok(Transcription {
                        response: Response {
                            metadata: json!({}),
                            results: Results { channels: vec![] },
                        },
                        provider: "deepgram".into(),
                        model: "nova-3".into(),
                        coverage: None,
                    })
                })
            },
        );
        let error = transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            fixture.wav(),
            silent,
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(message(&error), EMPTY_TRANSCRIPT);
        assert_eq!(
            fixture
                .rows("SELECT id FROM transcripts WHERE session_id = ? AND deleted_at IS NULL")
                .await
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_transcript_for_a_note_deleted_before_it_is_saved_counts_as_canceled() {
        let fixture = Fixture::new().await;
        let session = fixture.session.clone();
        fixture
            .runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET deleted_at = '2026-01-01T00:00:00.000Z' WHERE id = ?"
                            .into(),
                        vec![json!(session)],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let error = transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            fixture.wav(),
            fake(&["Hello"]),
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ServiceError::Cancelled), "{error:?}");
    }

    #[tokio::test]
    async fn deleting_a_recording_removes_the_files_and_marks_the_audio_absent() {
        let fixture = Fixture::new().await;
        let directory = fixture.audio_directory();
        import_audio(
            &fixture.runtime,
            directory.clone(),
            fixture.session.clone(),
            fixture.wav(),
            quiet(),
        )
        .await
        .unwrap();
        delete_audio(&fixture.runtime, directory.clone(), fixture.session.clone())
            .await
            .unwrap();
        assert!(!directory.join("audio.mp3").exists());
        let rows = fixture.rows("SELECT a.deleted_at IS NOT NULL AS deleted, l.availability FROM session_attachments a JOIN attachment_local_state l ON l.attachment_id = a.id WHERE a.session_id = ?").await;
        assert_eq!(rows[0]["deleted"], 1);
        assert_eq!(rows[0]["availability"], "absent");
    }

    #[tokio::test]
    async fn dont_save_audio_keeps_a_transcribed_archive_while_it_holds_untranscribed_audio() {
        let fixture = Fixture::new().await;
        let directory = fixture.audio_directory();
        import_audio(
            &fixture.runtime,
            directory.clone(),
            fixture.session.clone(),
            fixture.wav(),
            quiet(),
        )
        .await
        .unwrap();
        let words =
            json!([{"id": "w1", "text": "hello", "start_ms": 0, "end_ms": 400, "channel": 0}])
                .to_string();
        let session_id = fixture.session.0.to_string();
        fixture
            .runtime
            .submit(move |services| async move {
                let pool = services.db.pool();
                sqlx::query(
                    "INSERT INTO app_settings (id, value_json) VALUES ('audio_retention', '\"none\"')",
                )
                .execute(pool)
                .await
                .map_err(failure)?;
                sqlx::query(
                    "INSERT INTO transcripts (id, session_id, started_at_ms, words_json)
                     VALUES ('t1', ?, 0, ?)",
                )
                .bind(&session_id)
                .bind(&words)
                .execute(pool)
                .await
                .map_err(failure)?;
                sqlx::query(
                    "UPDATE session_attachments
                     SET metadata_json = '{\"transcript_status\":\"complete\",\"untranscribed_audio\":true}'
                     WHERE session_id = ? AND source_type = 'session_audio'",
                )
                .bind(&session_id)
                .execute(pool)
                .await
                .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert!(
            !apply_retention(&fixture.runtime, directory.clone(), fixture.session.clone())
                .await
                .unwrap()
        );
        assert!(directory.join("audio.mp3").exists());

        fixture
            .rows("UPDATE session_attachments SET metadata_json = json_remove(metadata_json, '$.untranscribed_audio') WHERE session_id = ?")
            .await;
        assert!(
            apply_retention(&fixture.runtime, directory.clone(), fixture.session.clone())
                .await
                .unwrap()
        );
        assert!(!directory.join("audio.mp3").exists());
    }

    #[tokio::test]
    async fn retention_removal_of_backed_up_audio_cancels_queued_restore_and_skips_rehydration() {
        let fixture = Fixture::new().await;
        let directory = fixture.audio_directory();
        import_audio(
            &fixture.runtime,
            directory.clone(),
            fixture.session.clone(),
            fixture.wav(),
            quiet(),
        )
        .await
        .unwrap();

        let session_id = fixture.session.0.to_string();
        let attachment_id = format!("session-audio:{session_id}");
        let object_key =
            "11111111-1111-4111-8111-111111111111/88888888-8888-4888-8888-888888888888.anb1";
        let words =
            json!([{"id": "w1", "text": "hello", "start_ms": 0, "end_ms": 400, "channel": 0}])
                .to_string();
        let s_id = session_id.clone();
        let att_id = attachment_id.clone();
        fixture
            .runtime
            .submit(move |services| async move {
                sqlx::query(
                    "INSERT INTO app_settings (id, value_json) VALUES ('audio_retention', '\"none\"')",
                )
                .execute(services.db.pool())
                .await
                .map_err(failure)?;
                sqlx::query(
                    "INSERT INTO transcripts (id, session_id, started_at_ms, words_json)
                     VALUES ('t1', ?, 0, ?)",
                )
                .bind(&s_id)
                .bind(&words)
                .execute(services.db.pool())
                .await
                .map_err(failure)?;
                sqlx::query(
                    "UPDATE session_attachments
                     SET storage_kind = 'private_cloud',
                         cloud_object_key = ?,
                         cloud_sync_enabled = 1,
                         metadata_json = '{\"transcript_status\":\"complete\"}'
                     WHERE id = ?",
                )
                .bind(object_key)
                .bind(&att_id)
                .execute(services.db.pool())
                .await
                .map_err(failure)?;
                sqlx::query(
                    "INSERT INTO attachment_transfer_jobs (
                       id, attachment_id, session_id, workspace_id, direction,
                       expected_sha256, expected_size_bytes, object_key, phase
                     )
                     SELECT 'queued-restore', id, session_id, workspace_id, 'download',
                            sha256, size_bytes, cloud_object_key, 'queued'
                     FROM session_attachments WHERE id = ?",
                )
                .bind(&att_id)
                .execute(services.db.pool())
                .await
                .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        {
            let s_id = session_id.clone();
            let att_id = attachment_id.clone();
            fixture
                .runtime
                .submit(move |services| async move {
                    let sha: String =
                        sqlx::query_scalar("SELECT sha256 FROM session_attachments WHERE id = ?")
                            .bind(&att_id)
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(failure)?;
                    let mut tx = services
                        .db
                        .pool()
                        .begin_with("BEGIN IMMEDIATE")
                        .await
                        .map_err(failure)?;
                    anlg_db_app::set_session_audio_retention_exempt(&mut tx, &s_id, &sha)
                        .await
                        .map_err(failure)?;
                    tx.commit().await.map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }
        assert!(
            !apply_retention(&fixture.runtime, directory.clone(), fixture.session.clone())
                .await
                .unwrap()
        );
        assert!(directory.join("audio.mp3").exists());
        {
            let s_id = session_id.clone();
            fixture
                .runtime
                .submit(move |services| async move {
                    let mut tx = services
                        .db
                        .pool()
                        .begin_with("BEGIN IMMEDIATE")
                        .await
                        .map_err(failure)?;
                    anlg_db_app::clear_session_audio_retention_exempt(&mut tx, &s_id)
                        .await
                        .map_err(failure)?;
                    tx.commit().await.map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        assert!(
            apply_retention(&fixture.runtime, directory.clone(), fixture.session.clone())
                .await
                .unwrap()
        );
        assert!(!directory.join("audio.mp3").exists());

        let s_id = session_id.clone();
        let att_id = attachment_id.clone();
        let (live_key, availability, queued_phase, reconciled, explicit_enqueued) = fixture
            .runtime
            .submit(move |services| async move {
                let pool = services.db.pool();
                let (live_key, availability): (String, String) = sqlx::query_as(
                    "SELECT a.cloud_object_key, l.availability
                     FROM session_attachments a
                     JOIN attachment_local_state l ON l.attachment_id = a.id
                     WHERE a.id = ? AND a.deleted_at IS NULL",
                )
                .bind(&att_id)
                .fetch_one(pool)
                .await
                .map_err(failure)?;
                let queued_phase: String = sqlx::query_scalar(
                    "SELECT phase FROM attachment_transfer_jobs WHERE id = 'queued-restore'",
                )
                .fetch_one(pool)
                .await
                .map_err(failure)?;
                let reconciled = anlg_attachment_sync_core::reconcile_transfer_jobs(pool)
                    .await
                    .map_err(failure)?;
                let active_downloads: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM attachment_transfer_jobs
                     WHERE attachment_id = ? AND direction = 'download' AND phase <> 'completed'",
                )
                .bind(&att_id)
                .fetch_one(pool)
                .await
                .map_err(failure)?;
                assert_eq!(active_downloads, 0);
                let explicit_enqueued =
                    anlg_attachment_sync_core::enqueue_attachment_hydration(pool, &s_id, &att_id)
                        .await
                        .map_err(failure)?;
                Ok((
                    live_key,
                    availability,
                    queued_phase,
                    reconciled,
                    explicit_enqueued,
                ))
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(live_key, object_key);
        assert_eq!(availability, "absent");
        assert_eq!(queued_phase, "completed");
        assert_eq!(reconciled, 0);
        assert!(explicit_enqueued);
    }

    #[tokio::test]
    async fn uploaded_subtitles_become_a_transcript_of_their_cues() {
        let fixture = Fixture::new().await;
        let path = fixture.directory.join("meeting.vtt");
        std::fs::write(&path, "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello there.\n\n00:00:03.000 --> 00:00:04.000\nGoodbye.\n").unwrap();
        assert_eq!(
            import_subtitle(&fixture.runtime, fixture.session.clone(), path)
                .await
                .unwrap(),
            2
        );
        let rows = fixture.rows("SELECT source, words_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL").await;
        assert_eq!(rows[0]["source"], "subtitle_import");
        let words: Vec<Value> =
            serde_json::from_str(rows[0]["words_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            (
                words[0]["text"].as_str(),
                words[0]["start_ms"].as_i64(),
                words[0]["end_ms"].as_i64()
            ),
            (Some("Hello there."), Some(1000), Some(2500))
        );
        assert_eq!(words[1]["channel"], 2);
    }

    #[tokio::test]
    async fn transcribing_an_older_audio_version_leaves_newer_untranscribed_audio_processing() {
        let fixture = Fixture::new().await;
        let audio = fixture.audio_directory().join("audio.wav");
        std::fs::create_dir_all(fixture.audio_directory()).unwrap();
        std::fs::copy(fixture.wav(), &audio).unwrap();
        catalog_session_audio_file(
            &fixture.runtime,
            audio.clone(),
            fixture.session.clone(),
            false,
        )
        .await
        .unwrap();
        let words = fake(&["Hello", "there."]);
        let (runtime, session, appended) = (
            fixture.runtime.clone(),
            fixture.session.clone(),
            audio.clone(),
        );
        let syncing: Transcriber = Arc::new(move |id, path, progress, warn, cancellation| {
            let (runtime, session, appended) = (runtime.clone(), session.clone(), appended.clone());
            let transcribed = words(id, path, progress, warn, cancellation);
            Box::pin(async move {
                std::fs::write(&appended, b"RIFF-appended-audio-only").unwrap();
                catalog_session_audio_file(&runtime, appended, session, true).await?;
                transcribed.await
            })
        });

        transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            audio,
            syncing,
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let rows = fixture
            .rows("SELECT json_extract(metadata_json, '$.transcript_status') AS status, json_extract(metadata_json, '$.untranscribed_audio') AS untranscribed FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        assert_eq!(rows[0]["status"], "processing");
        assert_eq!(rows[0]["untranscribed"], 1);
    }

    #[tokio::test]
    async fn a_recording_completes_even_if_its_file_cannot_be_hashed_after_transcription() {
        let fixture = Fixture::new().await;
        let audio = fixture.audio_directory().join("audio.wav");
        std::fs::create_dir_all(fixture.audio_directory()).unwrap();
        std::fs::copy(fixture.wav(), &audio).unwrap();
        catalog_session_audio_file(
            &fixture.runtime,
            audio.clone(),
            fixture.session.clone(),
            false,
        )
        .await
        .unwrap();
        let words = fake(&["Hello", "there."]);
        let removed = audio.clone();
        let removing: Transcriber = Arc::new(move |id, path, progress, warn, cancellation| {
            let transcribed = words(id, path, progress, warn, cancellation);
            let removed = removed.clone();
            Box::pin(async move {
                let output = transcribed.await;
                std::fs::remove_file(&removed).unwrap();
                output
            })
        });

        transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            audio,
            removing,
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let rows = fixture
            .rows("SELECT json_extract(metadata_json, '$.transcript_status') AS status FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        assert_eq!(rows[0]["status"], "complete");
    }

    #[tokio::test]
    async fn a_transcript_of_the_local_file_leaves_a_newer_synced_catalog_version_processing() {
        let fixture = Fixture::new().await;
        let audio = fixture.audio_directory().join("audio.wav");
        std::fs::create_dir_all(fixture.audio_directory()).unwrap();
        std::fs::copy(fixture.wav(), &audio).unwrap();
        catalog_session_audio_file(
            &fixture.runtime,
            audio.clone(),
            fixture.session.clone(),
            false,
        )
        .await
        .unwrap();
        fixture
            .rows("UPDATE session_attachments SET sha256 = 'newer-version', metadata_json = json_set(metadata_json, '$.untranscribed_audio', json('true')) WHERE session_id = ? AND source_type = 'session_audio'")
            .await;

        transcribe(
            &fixture.runtime,
            fixture.session.clone(),
            audio,
            fake(&["Hello", "there."]),
            quiet(),
            Arc::new(|_| {}),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let rows = fixture
            .rows("SELECT json_extract(metadata_json, '$.transcript_status') AS status, json_extract(metadata_json, '$.untranscribed_audio') AS untranscribed FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        assert_eq!(rows[0]["status"], "processing");
        assert_eq!(rows[0]["untranscribed"], 1);
        let transcripts = fixture
            .rows("SELECT id FROM transcripts WHERE session_id = ? AND deleted_at IS NULL")
            .await;
        assert_eq!(
            transcripts.len(),
            1,
            "the transcript of the older audio is kept"
        );
    }

    #[tokio::test]
    async fn an_uploaded_transcript_lets_retention_expire_audio_recorded_without_one() {
        let fixture = Fixture::new().await;
        let audio = fixture.audio_directory().join("audio.wav");
        std::fs::create_dir_all(fixture.audio_directory()).unwrap();
        std::fs::copy(fixture.wav(), &audio).unwrap();
        catalog_session_audio_file(&fixture.runtime, audio, fixture.session.clone(), true)
            .await
            .unwrap();
        let path = fixture.directory.join("meeting.srt");
        std::fs::write(&path, "1\n00:00:01,000 --> 00:00:02,000\nHello.\n").unwrap();
        import_subtitle(&fixture.runtime, fixture.session.clone(), path)
            .await
            .unwrap();
        let rows = fixture
            .rows("SELECT json_extract(metadata_json, '$.transcript_status') AS status, json_extract(metadata_json, '$.untranscribed_audio') AS untranscribed FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        assert_eq!(rows[0]["status"], "complete");
        assert!(rows[0]["untranscribed"].is_null());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_uploaded_transcript_leaves_audio_synced_while_it_was_read_untranscribed() {
        let fixture = Fixture::new().await;
        let audio = fixture.audio_directory().join("audio.wav");
        std::fs::create_dir_all(fixture.audio_directory()).unwrap();
        std::fs::copy(fixture.wav(), &audio).unwrap();
        catalog_session_audio_file(&fixture.runtime, audio, fixture.session.clone(), false)
            .await
            .unwrap();
        let path = fixture.directory.join("meeting.srt");
        assert!(
            crate::platform::process::command("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (reading, reader_opened) = std::sync::mpsc::channel();
        let (synced, sync_done) = std::sync::mpsc::channel::<()>();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (pipe, finished) = (path.clone(), done.clone());
        let writer = std::thread::spawn(move || {
            let mut first = true;
            loop {
                let Ok(mut writer) = std::fs::OpenOptions::new().write(true).open(&pipe) else {
                    return;
                };
                if finished.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                if std::mem::take(&mut first) {
                    let _ = reading.send(());
                    let _ = sync_done.recv();
                }
                let _ = std::io::Write::write_all(
                    &mut writer,
                    b"1\n00:00:01,000 --> 00:00:02,000\nHello.\n",
                );
            }
        });
        let (runtime, session, pipe) = (
            fixture.runtime.clone(),
            fixture.session.clone(),
            path.clone(),
        );
        let import = tokio::spawn(async move { import_subtitle(&runtime, session, pipe).await });
        tokio::task::spawn_blocking(move || reader_opened.recv().unwrap())
            .await
            .unwrap();
        fixture
            .rows("UPDATE session_attachments SET sha256 = 'newer-version', metadata_json = json_set(metadata_json, '$.untranscribed_audio', json('true')) WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        synced.send(()).unwrap();
        assert_eq!(import.await.unwrap().unwrap(), 1);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let reader = std::fs::File::open(&path).unwrap();
        writer.join().unwrap();
        drop(reader);

        let rows = fixture
            .rows("SELECT json_extract(metadata_json, '$.transcript_status') AS status, json_extract(metadata_json, '$.untranscribed_audio') AS untranscribed FROM session_attachments WHERE session_id = ? AND source_type = 'session_audio'")
            .await;
        assert_eq!(rows[0]["status"], "processing");
        assert_eq!(rows[0]["untranscribed"], 1);
    }

    #[tokio::test]
    async fn picked_opus_import_subtracts_duration_while_dropped_and_calendar_guards_hold() {
        let fixture = Fixture::new().await;
        let opus_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/audio-norm/tests/data/opus-120ms-packets.ogg");
        let opus_path = fixture.directory.join("voice-note.opus");
        std::fs::copy(&opus_fixture, &opus_path).unwrap();

        let metadata = read_source_metadata(opus_path).await.unwrap();
        let duration_ms = metadata
            .duration_ms
            .expect("Opus source_metadata should report duration");
        assert!(
            (2_900..=3_100).contains(&duration_ms),
            "expected ~3000ms duration, got {duration_ms}ms"
        );
        let picked_anchor = chrono::DateTime::parse_from_rfc3339(
            metadata
                .created_at
                .as_deref()
                .or(metadata.modified_at.as_deref())
                .unwrap(),
        )
        .unwrap();
        let expected_picked = (picked_anchor
            - chrono::Duration::milliseconds(i64::try_from(duration_ms).unwrap()))
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

        date_note(
            &fixture.runtime,
            fixture.session.clone(),
            Some(metadata.clone()),
            None,
            false,
        )
        .await;
        let rows = fixture
            .rows("SELECT created_at FROM sessions WHERE id = ?")
            .await;
        assert_eq!(
            rows[0]["created_at"].as_str(),
            Some(expected_picked.as_str())
        );

        let dropped_anchor =
            chrono::DateTime::parse_from_rfc3339(metadata.modified_at.as_deref().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        date_note(
            &fixture.runtime,
            fixture.session.clone(),
            Some(metadata.clone()),
            None,
            true,
        )
        .await;
        let rows = fixture
            .rows("SELECT created_at FROM sessions WHERE id = ?")
            .await;
        assert_eq!(
            rows[0]["created_at"].as_str(),
            Some(dropped_anchor.as_str())
        );

        let calendar_date = "2026-01-01T00:00:00.000Z";
        let session = fixture.session.clone();
        fixture
            .runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET created_at = ?, event_json = '{\"id\":\"ev-1\"}' WHERE id = ?".into(),
                        vec![json!(calendar_date), json!(session)],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        date_note(
            &fixture.runtime,
            fixture.session.clone(),
            Some(metadata),
            None,
            false,
        )
        .await;
        let rows = fixture
            .rows("SELECT created_at FROM sessions WHERE id = ?")
            .await;
        assert_eq!(rows[0]["created_at"].as_str(), Some(calendar_date));
    }

    #[tokio::test]
    async fn picked_chained_opus_and_webm_use_decoded_audio_duration_for_note_date() {
        fn ogg_crc(page: &[u8]) -> u32 {
            let mut crc = 0u32;
            for &byte in page {
                crc ^= u32::from(byte) << 24;
                for _ in 0..8 {
                    if crc & 0x8000_0000 != 0 {
                        crc = (crc << 1) ^ 0x04c1_1db7;
                    } else {
                        crc <<= 1;
                    }
                }
            }
            crc
        }

        fn rewrite_ogg_serial(bytes: &[u8], new_serial: u32) -> Vec<u8> {
            let mut out = bytes.to_vec();
            let mut offset = 0usize;
            while offset + 27 <= out.len() {
                assert_eq!(&out[offset..offset + 4], b"OggS");
                let segment_count = usize::from(out[offset + 26]);
                let header_len = 27 + segment_count;
                let body_len: usize = out[offset + 27..offset + header_len]
                    .iter()
                    .map(|&seg| usize::from(seg))
                    .sum();
                let page_end = offset + header_len + body_len;
                out[offset + 14..offset + 18].copy_from_slice(&new_serial.to_le_bytes());
                out[offset + 22..offset + 26].fill(0);
                let crc = ogg_crc(&out[offset..page_end]);
                out[offset + 22..offset + 26].copy_from_slice(&crc.to_le_bytes());
                offset = page_end;
            }
            assert_eq!(offset, out.len());
            out
        }

        let chained_fixture = Fixture::new().await;
        let link_1 = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../crates/audio-norm/tests/data/opus-120ms-packets.ogg"),
        )
        .unwrap();
        let link_2 = rewrite_ogg_serial(&link_1, 0x1234_5678);
        let chained_path = chained_fixture.directory.join("chained.opus");
        let mut combined = Vec::with_capacity(link_1.len() + link_2.len());
        combined.extend_from_slice(&link_1);
        combined.extend_from_slice(&link_2);
        std::fs::write(&chained_path, combined).unwrap();

        let chained_meta = read_source_metadata(chained_path.clone()).await.unwrap();
        assert_eq!(
            chained_meta.duration_ms, None,
            "chained Ogg source_metadata should not report first-link-only duration"
        );
        let chained_audio = import_audio(
            &chained_fixture.runtime,
            chained_fixture.audio_directory(),
            chained_fixture.session.clone(),
            chained_path,
            quiet(),
        )
        .await
        .unwrap();
        let chained_anchor = chrono::DateTime::parse_from_rfc3339(
            chained_meta
                .created_at
                .as_deref()
                .or(chained_meta.modified_at.as_deref())
                .unwrap(),
        )
        .unwrap();
        date_note(
            &chained_fixture.runtime,
            chained_fixture.session.clone(),
            Some(chained_meta),
            Some(chained_audio),
            false,
        )
        .await;
        let rows = chained_fixture
            .rows("SELECT created_at FROM sessions WHERE id = ?")
            .await;
        let stored_chained =
            chrono::DateTime::parse_from_rfc3339(rows[0]["created_at"].as_str().unwrap()).unwrap();
        let chained_delta_ms = (chained_anchor - stored_chained).num_milliseconds();
        assert!(
            (5_500..=6_500).contains(&chained_delta_ms),
            "expected ~6000ms full chained Opus duration subtracted, got {chained_delta_ms}ms"
        );

        let webm_fixture = Fixture::new().await;
        let mut webm_bytes = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../crates/audio-norm/tests/data/opus-5.1.webm"),
        )
        .unwrap();
        let duration_pos = webm_bytes
            .windows(3)
            .position(|window| window == [0x44, 0x89, 0x88])
            .expect("WebM fixture should contain an 8-byte Info.Duration element");
        webm_bytes[duration_pos + 3..duration_pos + 11]
            .copy_from_slice(&60_000.0_f64.to_be_bytes());
        let webm_path = webm_fixture.directory.join("longer-video.webm");
        std::fs::write(&webm_path, webm_bytes).unwrap();

        let mut webm_meta = read_source_metadata(webm_path.clone()).await.unwrap();
        assert_eq!(
            webm_meta.duration_ms, None,
            "WebM source_metadata should not trust container Info.Duration"
        );
        let webm_audio = import_audio(
            &webm_fixture.runtime,
            webm_fixture.audio_directory(),
            webm_fixture.session.clone(),
            webm_path,
            quiet(),
        )
        .await
        .unwrap();
        let webm_anchor = chrono::DateTime::parse_from_rfc3339(
            webm_meta
                .created_at
                .as_deref()
                .or(webm_meta.modified_at.as_deref())
                .unwrap(),
        )
        .unwrap();
        webm_meta.duration_ms = Some(60_000);
        date_note(
            &webm_fixture.runtime,
            webm_fixture.session.clone(),
            Some(webm_meta),
            Some(webm_audio),
            false,
        )
        .await;
        let rows = webm_fixture
            .rows("SELECT created_at FROM sessions WHERE id = ?")
            .await;
        let stored_webm =
            chrono::DateTime::parse_from_rfc3339(rows[0]["created_at"].as_str().unwrap()).unwrap();
        let webm_delta_ms = (webm_anchor - stored_webm).num_milliseconds();
        assert!(
            (200..=1_500).contains(&webm_delta_ms),
            "expected ~500ms decoded WebM audio duration subtracted (not 60000ms), got {webm_delta_ms}ms"
        );
    }

    #[test]
    fn mixed_scaleway_chunks_keep_their_text_offsets_and_timing_sources() {
        let word = |text: &str, start: f64| Word {
            word: text.into(),
            start,
            end: start + 0.5,
            confidence: 1.,
            channel: 0,
            speaker: None,
            punctuated_word: None,
        };
        let response = Response {
            metadata: json!({"timing_segments_by_channel": [[
                {"start": 0., "source": "provider_word"},
                {"start": 600., "source": "synthetic_text"}
            ]]}),
            results: Results {
                channels: vec![Channel {
                    alternatives: vec![Alternatives {
                        transcript: "first last".into(),
                        confidence: 1.,
                        words: vec![word("first", 1.), word("last", 600.)],
                    }],
                }],
            },
        };
        let (words, _) = stored_words(&response, "scaleway");
        assert_eq!(words[1].text.as_deref(), Some(" last"));
        assert_eq!(words[1].start_ms, Some(600_000.));
        for (word, source) in words.iter().zip(["provider_word", "synthetic_text"]) {
            let metadata: serde_json::Value =
                serde_json::from_str(word.metadata.as_ref().unwrap().as_str().unwrap()).unwrap();
            assert_eq!(metadata["timing"]["source"], source);
        }
    }

    #[test]
    fn text_only_responses_get_evenly_timed_synthetic_words() {
        let response = Response {
            metadata: json!({}),
            results: Results {
                channels: vec![Channel {
                    alternatives: vec![Alternatives {
                        transcript: "Just text".into(),
                        confidence: 1.,
                        words: vec![],
                    }],
                }],
            },
        };
        let (words, hints) = stored_words(&response, "openai");
        assert!(hints.is_empty());
        assert_eq!(words[1].text.as_deref(), Some(" text"));
        assert_eq!(
            (words[1].start_ms, words[1].end_ms),
            (Some(400.), Some(800.))
        );
        assert!(
            words[0]
                .metadata
                .as_ref()
                .unwrap()
                .as_str()
                .unwrap()
                .contains("synthetic_text")
        );
        assert!(
            is_audio(Path::new("call.M4A"))
                && is_audio(Path::new("voice-note.opus"))
                && !is_audio(Path::new("notes.txt"))
        );
    }

    #[gpui::test]
    fn clear_failed_removes_only_failed_jobs(cx: &mut gpui::TestAppContext) {
        let failed = SessionId("failed".into());
        let running = SessionId("running".into());
        let running_job = Job::Running {
            phase: Phase::Transcribing,
            percentage: 0.5,
        };
        let uploads = cx.new(|_| {
            let mut uploads = Uploads::default();
            uploads
                .jobs
                .insert(failed.clone(), Job::Failed("provider error".into()));
            uploads.jobs.insert(running.clone(), running_job.clone());
            uploads
        });
        uploads.update(cx, |uploads, cx| {
            uploads.clear_failed(&failed, cx);
            uploads.clear_failed(&running, cx);
        });
        uploads.read_with(cx, |uploads, _| {
            assert_eq!(uploads.job(&failed), None);
            assert_eq!(uploads.job(&running), Some(&running_job));
        });
    }

    #[gpui::test]
    fn capture_transcribed_announces_an_if_empty_summary_request(cx: &mut gpui::TestAppContext) {
        let uploads = cx.update(Uploads::global);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = events.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&uploads, move |_, event, _| {
                if let UploadEvent::Transcribed(session) = event {
                    recorded.lock().unwrap().push(session.clone());
                }
            })
        });
        let session = SessionId("live-session".into());
        cx.update(|cx| {
            uploads.update(cx, |uploads, cx| {
                uploads.capture_transcribed(session.clone(), cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(*events.lock().unwrap(), vec![session.clone()]);
        assert_eq!(
            cx.update(|cx| uploads.update(cx, |uploads, _| uploads.claim_summary(&session))),
            Some(true)
        );
        assert_eq!(
            cx.update(|cx| uploads.update(cx, |uploads, _| uploads.claim_summary(&session))),
            None
        );
    }

    #[gpui::test]
    fn job_transitions_follow_the_slot_table(cx: &mut gpui::TestAppContext) {
        let session = SessionId("table".into());
        let run = |id| Run {
            id,
            cancellation: CancellationToken::new(),
            request: Request::Import,
        };
        let running = |phase, percentage| Some(Job::Running { phase, percentage });
        let failed = |message: &str| Some(Job::Failed(message.to_owned().into()));
        let (idle, busy, deleting) = ("idle", "running", "deleting");
        let cases = vec![
            (
                "idle",
                JobEvent::Start(run(2), Phase::Transcribing),
                true,
                running(Phase::Transcribing, 0.),
                busy,
                None,
            ),
            (
                "idle",
                JobEvent::Fail("no host".into()),
                true,
                failed("no host"),
                idle,
                None,
            ),
            (
                "idle",
                JobEvent::Update(1, Update::Progress(0.5)),
                false,
                None,
                idle,
                None,
            ),
            (
                "idle",
                JobEvent::Finish(1, Ok(())),
                true,
                None,
                idle,
                Some(true),
            ),
            ("idle", JobEvent::Stop, false, None, idle, None),
            ("idle", JobEvent::ClearFailed, false, None, idle, None),
            ("idle", JobEvent::Delete, true, None, deleting, None),
            ("idle", JobEvent::Deleted, false, None, idle, None),
            (
                "running",
                JobEvent::Start(run(2), Phase::Transcribing),
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Fail("no host".into()),
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Update(1, Update::Phase(Phase::Transcribing)),
                true,
                running(Phase::Transcribing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Update(1, Update::Progress(1.5)),
                true,
                running(Phase::Importing, 1.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Update(2, Update::Progress(0.5)),
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Finish(1, Ok(())),
                true,
                None,
                idle,
                Some(true),
            ),
            (
                "running",
                JobEvent::Finish(1, Err(ServiceError::Cancelled)),
                true,
                None,
                idle,
                None,
            ),
            (
                "running",
                JobEvent::Finish(1, Err(failure("provider error"))),
                true,
                failed("provider error"),
                idle,
                None,
            ),
            (
                "running",
                JobEvent::Finish(2, Ok(())),
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            ("running", JobEvent::Stop, true, None, idle, None),
            (
                "running",
                JobEvent::ClearFailed,
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Delete,
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "running",
                JobEvent::Deleted,
                false,
                running(Phase::Importing, 0.),
                busy,
                None,
            ),
            (
                "deleting",
                JobEvent::Start(run(2), Phase::Transcribing),
                false,
                None,
                deleting,
                None,
            ),
            (
                "deleting",
                JobEvent::Fail("no host".into()),
                false,
                None,
                deleting,
                None,
            ),
            (
                "deleting",
                JobEvent::Finish(1, Ok(())),
                false,
                None,
                deleting,
                None,
            ),
            ("deleting", JobEvent::Stop, false, None, deleting, None),
            (
                "deleting",
                JobEvent::Update(1, Update::Progress(0.5)),
                false,
                None,
                deleting,
                None,
            ),
            (
                "deleting",
                JobEvent::ClearFailed,
                false,
                None,
                deleting,
                None,
            ),
            ("deleting", JobEvent::Delete, false, None, deleting, None),
            ("deleting", JobEvent::Deleted, true, None, idle, None),
            (
                "failed",
                JobEvent::Start(run(2), Phase::Transcribing),
                true,
                running(Phase::Transcribing, 0.),
                busy,
                None,
            ),
            (
                "failed",
                JobEvent::Fail("no host".into()),
                true,
                failed("no host"),
                idle,
                None,
            ),
            (
                "failed",
                JobEvent::Update(1, Update::Progress(0.5)),
                false,
                failed("provider error"),
                idle,
                None,
            ),
            (
                "failed",
                JobEvent::Stop,
                false,
                failed("provider error"),
                idle,
                None,
            ),
            ("failed", JobEvent::ClearFailed, true, None, idle, None),
            (
                "failed",
                JobEvent::Delete,
                true,
                failed("provider error"),
                deleting,
                None,
            ),
            (
                "failed",
                JobEvent::Deleted,
                false,
                failed("provider error"),
                idle,
                None,
            ),
        ];
        for (from, event, accepted, job, slot, summary) in cases {
            let label = format!(
                "{from} + {}",
                match &event {
                    JobEvent::Start(..) => "start",
                    JobEvent::Fail(_) => "fail",
                    JobEvent::Update(..) => "update",
                    JobEvent::Finish(..) => "finish",
                    JobEvent::Stop => "stop",
                    JobEvent::ClearFailed => "clear failed",
                    JobEvent::Delete => "delete",
                    JobEvent::Deleted => "deleted",
                }
            );
            let uploads = cx.new(|_| Uploads::default());
            let cancellation = CancellationToken::new();
            let (result, after) = uploads.update(cx, |uploads, cx| {
                let first = run(1);
                match from {
                    "running" => {
                        let first = Run {
                            cancellation: cancellation.clone(),
                            ..first
                        };
                        uploads.transition(&session, JobEvent::Start(first, Phase::Importing), cx)
                    }
                    "deleting" => uploads.transition(&session, JobEvent::Delete, cx),
                    "failed" => {
                        uploads.transition(&session, JobEvent::Fail("provider error".into()), cx)
                    }
                    _ => true,
                };
                let stopping = matches!(event, JobEvent::Stop);
                let result = uploads.transition(&session, event, cx);
                let after = match (uploads.running(&session), uploads.deleting(&session)) {
                    (true, false) => busy,
                    (false, true) => deleting,
                    (false, false) => idle,
                    (true, true) => "both",
                };
                assert_eq!(
                    cancellation.is_cancelled(),
                    stopping && from == "running",
                    "{label}"
                );
                assert_eq!(uploads.claim_summary(&session), summary, "{label}");
                (result, after)
            });
            assert_eq!(result, accepted, "{label}");
            assert_eq!(
                uploads.read_with(cx, |uploads, _| uploads.job(&session).cloned()),
                job,
                "{label}"
            );
            assert_eq!(after, slot, "{label}");
        }
    }

    struct Busy {
        directory: tempfile::TempDir,
        runtime: RuntimeHandle,
        session: SessionId,
        uploads: Entity<Uploads>,
    }

    impl Busy {
        fn new(cx: &mut gpui::TestAppContext) -> Self {
            struct Vault(PathBuf);
            impl anlg_storage::StorageRuntime for Vault {
                fn global_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                    Ok(self.0.clone())
                }
                fn vault_base(&self) -> std::result::Result<PathBuf, anlg_storage::Error> {
                    Ok(self.0.clone())
                }
            }
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: directory.path().join("db.sqlite"),
            })
            .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let session =
                futures::executor::block_on(runtime.create_note("Busy".into()).unwrap().receive())
                    .unwrap()
                    .summary
                    .id;
            let resolver: super::super::capture::StartResolver =
                Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) }));
            let capture = super::super::capture::CaptureService::spawn(
                runtime.clone(),
                Arc::new(anlg_audio_mock::MockAudio::new(1)),
                Arc::new(Vault(directory.path().to_path_buf())),
                resolver,
            )
            .unwrap();
            let uploads = cx.update(|cx| {
                cx.set_global(MeetingServices {
                    capture,
                    playback: super::super::playback::Playback::spawn().unwrap(),
                    vault: directory.path().to_path_buf(),
                });
                cx.set_global(TranscriberGlobal(fake(&["Unused."])));
                Uploads::global(cx)
            });
            Self {
                directory,
                runtime,
                session,
                uploads,
            }
        }

        fn start_held(
            &self,
            cx: &mut gpui::TestAppContext,
        ) -> futures::channel::oneshot::Sender<()> {
            let (release, released) = futures::channel::oneshot::channel::<()>();
            let (runtime, session) = (self.runtime.clone(), self.session.clone());
            self.uploads.update(cx, |uploads, cx| {
                uploads.start(
                    &runtime,
                    session,
                    Phase::Transcribing,
                    Request::Import,
                    cx,
                    move |_, _, _, _| {
                        Box::pin(async move {
                            let _ = released.await;
                            Ok(())
                        })
                    },
                )
            });
            assert!(
                self.uploads
                    .read_with(cx, |uploads, _| uploads.running(&self.session))
            );
            release
        }
    }

    #[gpui::test]
    fn upload_transcript_while_transcribing_is_refused(cx: &mut gpui::TestAppContext) {
        let busy = Busy::new(cx);
        let release = busy.start_held(cx);
        let mut imported = futures::executor::block_on(
            busy.runtime
                .watch_query(
                    "SELECT words_json FROM transcripts WHERE session_id = ? AND source = 'subtitle_import' AND deleted_at IS NULL".into(),
                    vec![json!(busy.session)],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let import = |cx: &mut gpui::TestAppContext, name: &str, cue: &str| {
            let path = busy.directory.path().join(name);
            std::fs::write(
                &path,
                format!("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n{cue}\n"),
            )
            .unwrap();
            let (runtime, session) = (busy.runtime.clone(), busy.session.clone());
            busy.uploads.update(cx, |uploads, cx| {
                uploads.import_transcript(&runtime, session, path, cx)
            });
        };
        import(cx, "early.vtt", "Too early.");
        let id = busy.uploads.read_with(cx, |uploads, _| uploads.next_run);
        busy.uploads.update(cx, |uploads, cx| {
            uploads.finish(&busy.session, id, Ok(()), cx)
        });
        import(cx, "late.vtt", "Just in time.");
        let rows = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    imported
                        .snapshots
                        .wait_for(|snapshot| !snapshot.rows.is_empty()),
                )
                .await
            })
            .unwrap()
            .unwrap()
            .rows
            .clone();
        let text = format!("{rows:?}");
        assert!(
            text.contains("Just in time.") && !text.contains("Too early."),
            "{text}"
        );
        drop(release);
        futures::executor::block_on(busy.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_import_finishing_after_its_note_is_deleted_waits_for_undo(cx: &mut gpui::TestAppContext) {
        for undone_first in [false, true] {
            let busy = Busy::new(cx);
            let release = busy.start_held(cx);
            busy.uploads.update(cx, |uploads, cx| {
                uploads.abandon(std::slice::from_ref(&busy.session), cx);
                assert_eq!(uploads.job(&busy.session), None);
                if undone_first {
                    uploads.resume(&busy.runtime, &busy.session, cx);
                }
            });
            drop(release);
            futures::executor::block_on(busy.runtime.shutdown()).unwrap();
            cx.run_until_parked();
            if !undone_first {
                busy.uploads.update(cx, |uploads, cx| {
                    assert_eq!(uploads.claim_summary(&busy.session), None);
                    uploads.resume(&busy.runtime, &busy.session, cx);
                });
                cx.run_until_parked();
            }
            busy.uploads.update(cx, |uploads, _| {
                assert_eq!(uploads.claim_summary(&busy.session), Some(true));
                assert_eq!(
                    uploads.job(&busy.session),
                    None,
                    "a finished import must not be transcribed again"
                );
            });
        }
    }

    #[gpui::test]
    fn a_new_transcript_waiting_for_an_answer_is_dropped_once_its_note_is_deleted_for_good(
        cx: &mut gpui::TestAppContext,
    ) {
        for (undone, answered_first) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let busy = Busy::new(cx);
            let replacement = Arc::new(Replacement {
                words: Vec::new(),
                hints: Vec::new(),
                started_at: chrono::Utc::now(),
                provider: "deepgram".into(),
                model: "synthetic".into(),
                audio_sha256: None,
                coverage: Vec::new(),
                latency_ms: 0,
            });
            let held = Arc::downgrade(&replacement);
            let unmatched = UnmatchedNames {
                replacement,
                original: Original { words: 0, names: 0 },
                people: Vec::new(),
            };
            let (release, released) = futures::channel::oneshot::channel::<()>();
            busy.uploads.update(cx, |uploads, cx| {
                uploads.start(
                    &busy.runtime,
                    busy.session.clone(),
                    Phase::Transcribing,
                    Request::Retranscribe {
                        words: futures::future::ready(Ok(0)).boxed().shared(),
                    },
                    cx,
                    move |_, _, updates, _| {
                        Box::pin(async move {
                            let _ = released.await;
                            let _ = updates.unbounded_send(Update::NamesUnmatched(unmatched));
                            Err(ServiceError::Cancelled)
                        })
                    },
                );
                uploads.abandon(std::slice::from_ref(&busy.session), cx);
            });
            let settle = |cx: &mut gpui::TestAppContext| {
                busy.uploads.update(cx, |uploads, cx| {
                    if undone {
                        uploads.resume(&busy.runtime, &busy.session, cx)
                    } else {
                        uploads.forget(&busy.session, cx)
                    }
                })
            };
            if !answered_first {
                settle(cx);
            }
            drop(release);
            futures::executor::block_on(busy.runtime.shutdown()).unwrap();
            cx.run_until_parked();
            if answered_first {
                assert!(held.upgrade().is_some());
                settle(cx);
                cx.run_until_parked();
            }
            assert_eq!(held.upgrade().is_some(), undone);
            busy.uploads.read_with(cx, |uploads, _| {
                assert_eq!(uploads.unmatched_names(&busy.session).is_some(), undone);
                assert!(!uploads.running(&busy.session));
                assert!(!uploads.retrying(&busy.session));
            });
        }
    }

    #[gpui::test]
    fn a_replaced_job_finishing_after_its_note_is_deleted_again_stays_silent(
        cx: &mut gpui::TestAppContext,
    ) {
        let busy = Busy::new(cx);
        let delete = |cx: &mut gpui::TestAppContext| {
            busy.uploads.update(cx, |uploads, cx| {
                uploads.abandon(std::slice::from_ref(&busy.session), cx)
            })
        };
        let first = busy.start_held(cx);
        delete(cx);
        busy.uploads.update(cx, |uploads, cx| {
            uploads.resume(&busy.runtime, &busy.session, cx)
        });
        let second = busy.start_held(cx);
        delete(cx);
        drop((first, second));
        futures::executor::block_on(busy.runtime.shutdown()).unwrap();
        cx.run_until_parked();
        busy.uploads.update(cx, |uploads, cx| {
            assert_eq!(uploads.claim_summary(&busy.session), None);
            uploads.resume(&busy.runtime, &busy.session, cx);
            assert_eq!(uploads.claim_summary(&busy.session), Some(true));
        });
    }

    #[gpui::test]
    fn stop_after_save_still_requests_summary(cx: &mut gpui::TestAppContext) {
        let busy = Busy::new(cx);
        let release = busy.start_held(cx);
        let id = busy.uploads.read_with(cx, |uploads, _| uploads.next_run);
        busy.uploads.update(cx, |uploads, cx| {
            uploads.stop(&busy.session, cx);
            uploads.finish(&busy.session, id, Ok(()), cx);
        });
        assert_eq!(
            busy.uploads
                .update(cx, |uploads, _| uploads.claim_summary(&busy.session)),
            Some(true)
        );
        assert_eq!(
            busy.uploads
                .read_with(cx, |uploads, _| uploads.job(&busy.session).cloned()),
            None
        );
        drop(release);
        futures::executor::block_on(busy.runtime.shutdown()).unwrap();
    }
}
