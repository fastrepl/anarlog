use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anlg_listener_core::actors::recorder::{
    DELETE_ON_STOP, RecoveryAudioChunk, acknowledge_recovery_chunk,
    delete_transcribed_capture_audio_with, list_recovery_chunks_after,
    recover_interrupted_captures_protected,
};
use anlg_listener2_core::{
    BatchEvent, BatchFailureKind, BatchParams, BatchRuntime, CoverageCounts,
    remove_derived_recovery_audio, run_batch,
};
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, ServiceError, SessionId};
use futures::future::BoxFuture;
use serde_json::json;
use tokio::sync::Mutex;

use super::model::{Interval, MAX_TEXT, MAX_WORDS, TranscriptionError, Word, failure};
use super::retention::{Activities, session_directory};
use super::store::TranscriptStore;
use super::store::{statement, string};

pub type RecoveryResolver =
    Arc<dyn Fn(SessionId, PathBuf) -> BoxFuture<'static, Result<BatchParams>> + Send + Sync>;

struct PendingDeletionState {
    holds: BTreeMap<String, usize>,
    epoch: u64,
}

static PENDING_DELETIONS: std::sync::Mutex<PendingDeletionState> =
    std::sync::Mutex::new(PendingDeletionState {
        holds: BTreeMap::new(),
        epoch: 0,
    });

/// Guards a note whose deletion can still be undone so concurrent startup recovery defers
/// orphan cleanup until Undo restores the note or deletion finalizes.
pub(crate) struct PendingDeletionHold(String);

impl PendingDeletionHold {
    pub(crate) fn acquire(session: &SessionId) -> Self {
        let mut state = PENDING_DELETIONS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        *state.holds.entry(session.0.to_string()).or_insert(0) += 1;
        Self(session.0.to_string())
    }
}

impl Drop for PendingDeletionHold {
    fn drop(&mut self) {
        let mut state = PENDING_DELETIONS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        if let Some(count) = state.holds.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                state.holds.remove(&self.0);
            }
        }
    }
}

fn pending_deletion_epoch(session: &SessionId) -> Option<u64> {
    let state = PENDING_DELETIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    (!state.holds.contains_key(session.0.as_ref())).then_some(state.epoch)
}

#[cfg(test)]
pub(crate) fn is_pending_deletion(session: &SessionId) -> bool {
    pending_deletion_epoch(session).is_none()
}

pub struct InterruptedCapture {
    pub session: SessionId,
    pub transcript: Arc<str>,
    pub title: Arc<str>,
    /// Whether the capture keeps its recording; discarding a "Don't save" capture deletes it.
    pub retained: bool,
    /// False once recovery failed in a way trying again can't fix: launches of this build leave
    /// the recording as it is.
    pub retries_next_launch: bool,
    pub result: Result<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryTargetState {
    Present,
    MissingTranscript,
    LockedSession,
    DeletedSession,
    DeletedTranscript,
    ForeignTranscript,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InheritedTargetsState {
    HasLive,
    HasConflict,
    NoneLive,
    LockedSession,
    DeletedSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrphanRevalidation {
    Orphaned(&'static str),
    Deferred,
    NotOrphaned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrphanCleanupOutcome {
    Cleaned(&'static str),
    Deferred,
    Aborted,
}

pub(super) const LEGACY_PRE_START_TOLERANCE_MS: i64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetReady {
    Ready,
    Deleted,
}

#[derive(Clone)]
pub(super) struct CaptureTarget {
    pub(super) transcript: Arc<str>,
    pub(super) started: i64,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) memo: String,
    pub(super) created_at: Option<String>,
    pub(super) owner_user_id: String,
    pub(super) retained: bool,
    /// True when the recorder stamped this attempt's chunks with `started` verbatim, so
    /// approximate legacy timestamp heuristics must never assign unrelated chunks to it.
    pub(super) exact_chunk_stamp: bool,
    pub(super) allow_legacy_pre_start: bool,
    /// Where this attempt's audio starts in the archive when it recorded without transcription,
    /// so its audio needs no provider.
    pub(super) audio_only: Option<u64>,
}

impl CaptureTarget {
    pub(super) fn earliest_chunk_ms(&self) -> i64 {
        if self.allow_legacy_pre_start {
            self.started.saturating_sub(LEGACY_PRE_START_TOLERANCE_MS)
        } else {
            self.started
        }
    }
}

struct ParsedMarker {
    session: SessionId,
    primary: CaptureTarget,
    inherited: Vec<CaptureTarget>,
    retained: bool,
    preserve_existing_archive: bool,
    /// The archive holds audio recorded without transcription, by this or an earlier attempt.
    untranscribed: bool,
    earliest: i64,
    /// The build whose recovery failed in a way trying again can't fix. That build leaves the
    /// recording as it is; another one may have fixed the failure.
    failed_build: Option<String>,
    notice_pending: bool,
    finished: bool,
    finished_offset: Option<u64>,
}

impl ParsedMarker {
    fn preserves_archive(&self) -> bool {
        self.retained
            || self.preserve_existing_archive
            || self.inherited.iter().any(|target| target.retained)
    }
}

pub(super) fn target_marker(target: &CaptureTarget) -> serde_json::Value {
    let mut marker = json!({
        "transcriptId": target.transcript.as_ref(),
        "startedAt": target.started,
        "createdAt": target.created_at.as_deref().unwrap_or_default(),
        "ownerUserId": target.owner_user_id.as_str(),
        "memo": target.memo.as_str(),
        "retainAudio": target.retained,
        "provider": target.provider.as_str(),
        "model": target.model.as_str(),
    });
    if target.exact_chunk_stamp {
        marker["exactChunkStamp"] = json!(true);
    }
    if let Some(offset) = target.audio_only {
        marker["audioOnly"] = json!(true);
        marker["audioOffsetMs"] = json!(offset);
    }
    marker
}

fn finite_i64(value: f64) -> Option<i64> {
    const MIN: f64 = i64::MIN as f64;
    const MAX_EXCLUSIVE: f64 = 9_223_372_036_854_775_808.0;
    let trunc = value.trunc();
    (value.is_finite() && (MIN..MAX_EXCLUSIVE).contains(&trunc)).then_some(trunc as i64)
}

fn marker_version(marker: &serde_json::Value) -> Option<i64> {
    marker["version"].as_i64().or_else(|| {
        marker["version"]
            .as_f64()
            .filter(|value| value.is_finite() && value.fract() == 0.0)
            .and_then(finite_i64)
    })
}

fn marker_timestamp(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().and_then(finite_i64))
}

pub(super) fn parse_target(value: &serde_json::Value) -> Option<CaptureTarget> {
    let raw_transcript = value["transcriptId"].as_str().filter(|id| !id.is_empty())?;
    let started = marker_timestamp(&value["startedAt"])?;
    // Older markers have no audioOnly; a present non-boolean can't say whether to transcribe,
    // and audio-only chunks are released only against where the archive holds them.
    let audio_only = match value.get("audioOnly") {
        Some(audio_only) if audio_only.as_bool()? => Some(value["audioOffsetMs"].as_u64()?),
        Some(_) | None => None,
    };
    Some(CaptureTarget {
        transcript: raw_transcript.to_owned().into(),
        started,
        provider: value["provider"].as_str().unwrap_or("").to_owned(),
        model: value["model"].as_str().unwrap_or("").to_owned(),
        memo: value["memo"].as_str().unwrap_or("").to_owned(),
        created_at: value["createdAt"]
            .as_str()
            .filter(|created| !created.is_empty())
            .map(str::to_owned),
        owner_user_id: value["ownerUserId"].as_str().unwrap_or("").to_owned(),
        retained: value["retainAudio"].as_bool().unwrap_or(true),
        exact_chunk_stamp: value["exactChunkStamp"].as_bool().unwrap_or(false),
        allow_legacy_pre_start: value["legacyPreStartWindow"].as_bool().unwrap_or(false),
        audio_only,
    })
}

pub(super) fn parse_inherited_target(value: &serde_json::Value) -> Option<CaptureTarget> {
    let mut target = parse_target(value)?;
    target.allow_legacy_pre_start = !target.exact_chunk_stamp;
    Some(target)
}

fn parse_marker_row(row: &serde_json::Value) -> Result<ParsedMarker> {
    let marker: serde_json::Value =
        serde_json::from_str(string(row, "value_json")?).map_err(failure)?;
    let raw_session = string(&marker, "sessionId")?;
    let raw_transcript = string(&marker, "transcriptId")?;
    if raw_session.is_empty() || raw_transcript.is_empty() {
        return Err(failure(
            "Invalid interrupted capture marker; original marker preserved.",
        ));
    }
    let session = SessionId(raw_session.to_owned().into());
    if string(row, "id")? != format!("capture_lifecycle_pending:{}", session.0)
        || marker_version(&marker) != Some(1)
    {
        return Err(failure(
            "Invalid interrupted capture marker; original marker preserved.",
        ));
    }
    let _started = marker_timestamp(&marker["startedAt"])
        .ok_or_else(|| failure("Invalid startedAt; original record preserved."))?;
    let primary = parse_target(&marker)
        .ok_or_else(|| failure("Invalid interrupted capture marker; original marker preserved."))?;
    let retained = marker["retainAudio"].as_bool().unwrap_or(true);
    let preserve_existing_archive = marker["preserveExistingArchive"].as_bool().unwrap_or(false);
    // Older markers have no untranscribedAudio; a present non-boolean can't say whether to keep
    // the audio.
    let untranscribed = match marker.get("untranscribedAudio") {
        Some(value) => value.as_bool().ok_or_else(|| {
            failure("Invalid untranscribed audio flag; original marker preserved.")
        })?,
        None => false,
    };
    let inherited_array = marker["inheritedCaptures"].as_array();
    let inherited: Vec<CaptureTarget> = inherited_array
        .into_iter()
        .flatten()
        .filter_map(parse_inherited_target)
        .filter(|capture| capture.transcript != primary.transcript)
        .collect();
    // Shipping's markers can inherit earlier captures, whose chunks belong to their own
    // transcripts; anything older is left over from finished captures.
    let earliest = inherited
        .iter()
        .map(CaptureTarget::earliest_chunk_ms)
        .fold(primary.earliest_chunk_ms(), i64::min);
    Ok(ParsedMarker {
        session,
        primary,
        inherited,
        retained,
        preserve_existing_archive,
        untranscribed,
        earliest,
        failed_build: marker["repairFailure"]["appVersion"]
            .as_str()
            .map(str::to_owned),
        notice_pending: marker["repairFailure"]["noticePending"] == true,
        finished: matches!(
            marker["summaryMode"].as_str(),
            Some("regenerate" | "if_empty" | "refresh")
        ),
        finished_offset: marker["audioOffsetMs"]
            .as_f64()
            .filter(|_| marker["chunkedAudio"] == true && marker["phase"] == "finalizing")
            .filter(|offset| {
                *offset > 0.0
                    || (*offset == 0.0
                        && marker["preserveExistingAudio"] == false
                        && marker["preserveExistingTranscript"] == false)
            })
            .map(|offset| offset.ceil() as u64),
    })
}

async fn check_transcript(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
) -> Result<RecoveryTargetState> {
    let session = session.clone();
    let transcript = transcript.clone();
    runtime
        .submit(move |services| async move {
            let session_rows = services
                .executor
                .execute(
                    "SELECT deleted_at, (locked = 0 OR id IN (SELECT value FROM json_each(?))) AS accessible FROM sessions WHERE id = ?".into(),
                    vec![super::access::param(), json!(session)],
                )
                .await
                .map_err(failure)?;
            let Some(session_row) = session_rows.first() else {
                return Ok(RecoveryTargetState::DeletedSession);
            };
            if !session_row["deleted_at"].is_null() {
                return Ok(RecoveryTargetState::DeletedSession);
            }
            if session_row["accessible"].as_i64().unwrap_or(0) == 0 {
                return Ok(RecoveryTargetState::LockedSession);
            }
            let rows = services
                .executor
                .execute(
                    "SELECT session_id, deleted_at FROM transcripts WHERE id = ?".into(),
                    vec![json!(transcript)],
                )
                .await
                .map_err(failure)?;
            match rows.first() {
                Some(row) => {
                    if row["session_id"].as_str() != Some(session.0.as_ref()) {
                        return Ok(RecoveryTargetState::ForeignTranscript);
                    }
                    if !row["deleted_at"].is_null() {
                        return Ok(RecoveryTargetState::DeletedTranscript);
                    }
                    Ok(RecoveryTargetState::Present)
                }
                None => Ok(RecoveryTargetState::MissingTranscript),
            }
        })?
        .receive()
        .await
}

async fn check_inherited_targets(
    runtime: &RuntimeHandle,
    session: &SessionId,
    inherited: &[CaptureTarget],
) -> Result<InheritedTargetsState> {
    let mut has_conflict = false;
    for target in inherited {
        match check_transcript(runtime, session, &target.transcript).await? {
            RecoveryTargetState::Present | RecoveryTargetState::MissingTranscript => {
                return Ok(InheritedTargetsState::HasLive);
            }
            RecoveryTargetState::ForeignTranscript => {
                has_conflict = true;
            }
            RecoveryTargetState::DeletedTranscript => {}
            RecoveryTargetState::LockedSession => {
                return Ok(InheritedTargetsState::LockedSession);
            }
            RecoveryTargetState::DeletedSession => {
                return Ok(InheritedTargetsState::DeletedSession);
            }
        }
    }
    Ok(if has_conflict {
        InheritedTargetsState::HasConflict
    } else {
        InheritedTargetsState::NoneLive
    })
}

async fn check_orphan_state(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
    inherited: &[CaptureTarget],
) -> Result<OrphanRevalidation> {
    match check_transcript(runtime, session, transcript).await? {
        RecoveryTargetState::DeletedSession => Ok(OrphanRevalidation::Orphaned("deleted note")),
        RecoveryTargetState::DeletedTranscript => {
            match check_inherited_targets(runtime, session, inherited).await? {
                InheritedTargetsState::DeletedSession => {
                    Ok(OrphanRevalidation::Orphaned("deleted note"))
                }
                InheritedTargetsState::NoneLive => {
                    Ok(OrphanRevalidation::Orphaned("deleted transcript"))
                }
                InheritedTargetsState::HasLive
                | InheritedTargetsState::HasConflict
                | InheritedTargetsState::LockedSession => Ok(OrphanRevalidation::NotOrphaned),
            }
        }
        RecoveryTargetState::Present
        | RecoveryTargetState::MissingTranscript
        | RecoveryTargetState::LockedSession
        | RecoveryTargetState::ForeignTranscript => Ok(OrphanRevalidation::NotOrphaned),
    }
}

async fn revalidate_orphaned(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
    inherited: &[CaptureTarget],
) -> Result<OrphanRevalidation> {
    for _ in 0..4 {
        let Some(epoch_before) = pending_deletion_epoch(session) else {
            return Ok(OrphanRevalidation::Deferred);
        };
        let state = check_orphan_state(runtime, session, transcript, inherited).await?;
        let Some(epoch_after) = pending_deletion_epoch(session) else {
            return Ok(OrphanRevalidation::Deferred);
        };
        if epoch_after != epoch_before {
            continue;
        }
        return Ok(state);
    }
    Ok(OrphanRevalidation::Deferred)
}

pub(super) async fn ensure_transcript_ready(
    runtime: &RuntimeHandle,
    store: &TranscriptStore,
    session: &SessionId,
    target: &CaptureTarget,
) -> Result<()> {
    match ensure_recovery_transcript_ready(runtime, store, session, target).await? {
        TargetReady::Ready => Ok(()),
        TargetReady::Deleted => Err(ServiceError::Conflict),
    }
}

async fn ensure_recovery_transcript_ready(
    runtime: &RuntimeHandle,
    store: &TranscriptStore,
    session: &SessionId,
    target: &CaptureTarget,
) -> Result<TargetReady> {
    match check_transcript(runtime, session, &target.transcript).await? {
        RecoveryTargetState::Present => {}
        RecoveryTargetState::MissingTranscript => {
            let session = session.clone();
            let transcript = target.transcript.clone();
            let provider = target.provider.clone();
            let model = target.model.clone();
            let started = target.started;
            let memo = target.memo.clone();
            let created_at = target.created_at.clone();
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(vec![statement(
                            "INSERT INTO transcripts (id, session_id, owner_user_id, workspace_id, source, provider, model, started_at_ms, memo, created_at) \
                             SELECT ?, id, owner_user_id, workspace_id, 'live_capture', ?, ?, ?, ?, COALESCE(?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
                             FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?))) \
                             AND NOT EXISTS (SELECT 1 FROM transcripts WHERE id = ?)",
                            vec![
                                json!(transcript),
                                json!(provider),
                                json!(model),
                                json!(started),
                                json!(memo),
                                json!(created_at),
                                json!(session),
                                super::access::param(),
                                json!(transcript),
                            ],
                            Some(1),
                        )])
                        .await
                        .map_err(|error| match error {
                            anlg_db_execute::Error::UnexpectedRowsAffected { .. } => {
                                ServiceError::Conflict
                            }
                            error => failure(error),
                        })?;
                    Ok(())
                })?
                .receive()
                .await?;
        }
        RecoveryTargetState::DeletedTranscript => return Ok(TargetReady::Deleted),
        RecoveryTargetState::LockedSession
        | RecoveryTargetState::DeletedSession
        | RecoveryTargetState::ForeignTranscript => {
            return Err(ServiceError::Conflict);
        }
    }
    store.fold(target.transcript.clone())?.receive().await?;
    Ok(TargetReady::Ready)
}

fn resolve_started_at_target<'a>(
    capture_started: i64,
    primary: &'a CaptureTarget,
    inherited: &'a [CaptureTarget],
) -> Option<&'a CaptureTarget> {
    // Prefer an exact start-time match first: current recorders stamp recovery chunks with the
    // marker's exact `startedAt`, keeping attempt ownership intact across wall-clock skew.
    if capture_started == primary.started {
        return Some(primary);
    }
    if let Some(target) = inherited
        .iter()
        .find(|capture| capture.started == capture_started)
    {
        return Some(target);
    }
    // Only legacy targets (recorded without an exact `capture_started_at_ms` stamp) participate
    // in approximate timestamp matching: pick the latest legacy attempt that started at or before
    // the chunk, falling back to the earliest target whose legacy 5-second pre-start window covers
    // the chunk (including an inherited legacy target promoted to primary by `discard`).
    inherited
        .iter()
        .chain(std::iter::once(primary))
        .filter(|capture| !capture.exact_chunk_stamp && capture_started >= capture.started)
        .max_by_key(|capture| capture.started)
        .or_else(|| {
            inherited
                .iter()
                .chain(std::iter::once(primary))
                .filter(|capture| {
                    capture.allow_legacy_pre_start && capture_started >= capture.earliest_chunk_ms()
                })
                .min_by_key(|capture| capture.started)
        })
}

pub(super) fn resolve_chunk_target<'a>(
    chunk: &RecoveryAudioChunk,
    primary: &'a CaptureTarget,
    inherited: &'a [CaptureTarget],
) -> Option<&'a CaptureTarget> {
    resolve_started_at_target(chunk.capture_started_at as i64, primary, inherited)
}

fn protected_archive_sessions_from_rows(rows: &[serde_json::Value]) -> HashSet<String> {
    let mut protected = HashSet::new();
    for row in rows {
        match parse_marker_row(row) {
            Ok(parsed)
                if parsed.preserves_archive()
                    || row["primary_transcript_unowned"].as_i64().unwrap_or(0) != 0 =>
            {
                protected.insert(parsed.session.0.to_string());
            }
            Ok(_) => {}
            Err(_) => {
                // Keep unreadable pending markers protected until the user resolves them.
                if let Some(session_id) = row["id"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("capture_lifecycle_pending:"))
                    .filter(|id| !id.is_empty())
                {
                    protected.insert(session_id.to_owned());
                }
            }
        }
    }
    protected
}

async fn pending_marker_rows(runtime: &RuntimeHandle) -> Result<Vec<serde_json::Value>> {
    let rows = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "SELECT a.id, a.value_json, \
                            CASE \
                                WHEN json_valid(a.value_json) AND json_extract(a.value_json, '$.transcriptId') IS NOT NULL \
                                THEN EXISTS ( \
                                    SELECT 1 FROM transcripts t \
                                    WHERE t.id = json_extract(a.value_json, '$.transcriptId') \
                                      AND (t.deleted_at IS NOT NULL OR t.session_id != substr(a.id, 27)) \
                                ) \
                                ELSE 0 \
                            END AS primary_transcript_unowned \
                     FROM app_settings a \
                     WHERE a.id GLOB 'capture_lifecycle_pending:*' \
                     ORDER BY a.id \
                     LIMIT 1001"
                        .into(),
                    Vec::new(),
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    if rows.len() > 1000 {
        return Err(failure(
            "Too many interrupted captures; recovery requires bounded pages.",
        ));
    }
    Ok(rows)
}

pub(super) async fn protected_archive_sessions(runtime: &RuntimeHandle) -> Result<HashSet<String>> {
    Ok(protected_archive_sessions_from_rows(
        &pending_marker_rows(runtime).await?,
    ))
}

pub async fn prepare_startup(runtime: &RuntimeHandle, vault: PathBuf) -> Result<Vec<SessionId>> {
    let rows = pending_marker_rows(runtime).await?;
    // Pass durably retained (and unreadable) pending marker session IDs into the filesystem
    // janitor so a stale `.delete-audio-on-stop` marker cannot unlink a retained archive even
    // when an unrelated unreadable sibling folder blocks directory lookup.
    let protected_sessions = protected_archive_sessions_from_rows(&rows);
    let sessions = vault.join("sessions");
    tokio::task::spawn_blocking(move || {
        recover_interrupted_captures_protected(&sessions, &protected_sessions).map_err(failure)
    })
    .await
    .map_err(failure)??;
    Ok(rows
        .iter()
        .filter_map(|row| {
            row["id"]
                .as_str()?
                .strip_prefix("capture_lifecycle_pending:")
                .filter(|id| !id.is_empty())
        })
        .map(|id| SessionId(id.to_owned().into()))
        .collect())
}

#[cfg(test)]
pub async fn recover_startup(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    resolver: RecoveryResolver,
) -> Result<Vec<InterruptedCapture>> {
    let sessions = prepare_startup(runtime, vault.clone()).await?;
    let mut reports = Vec::new();
    for session in sessions {
        if let Some(report) = recover_session(
            runtime,
            vault.clone(),
            activities.clone(),
            resolver.clone(),
            session,
        )
        .await?
        {
            reports.push(report);
        }
    }
    Ok(reports)
}

pub async fn recover_session(
    runtime: &RuntimeHandle,
    vault: PathBuf,
    activities: Activities,
    resolver: RecoveryResolver,
    session: SessionId,
) -> Result<Option<InterruptedCapture>> {
    let _lease = activities.acquire_for_recovery(&session).await?;
    let key = format!("capture_lifecycle_pending:{}", session.0);
    let rows = runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "SELECT a.id, a.value_json, COALESCE(s.title, '') AS title \
                     FROM app_settings a \
                     LEFT JOIN sessions s ON s.id = substr(a.id, 27) \
                     WHERE a.id = ? \
                     LIMIT 1"
                        .into(),
                    vec![json!(key)],
                )
                .await
                .map_err(failure)
        })?
        .receive()
        .await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    recover_marker_row(runtime, &vault, &activities, &resolver, row).await
}

async fn recover_marker_row(
    runtime: &RuntimeHandle,
    vault: &Path,
    activities: &Activities,
    resolver: &RecoveryResolver,
    row: serde_json::Value,
) -> Result<Option<InterruptedCapture>> {
    let parsed = match parse_marker_row(&row) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::warn!(
                id = row["id"].as_str().unwrap_or(""),
                %error,
                "skipping invalid interrupted capture marker; original record preserved"
            );
            return Ok(None);
        }
    };
    let retain_archive = parsed.preserves_archive();
    let ParsedMarker {
        session,
        primary,
        inherited,
        retained,
        untranscribed,
        earliest,
        failed_build,
        notice_pending,
        finished,
        finished_offset,
        ..
    } = parsed;
    let transcript = primary.transcript.clone();
    let mut primary_state = RecoveryTargetState::Present;
    for attempt in 0..2 {
        primary_state = match check_transcript(runtime, &session, &primary.transcript).await {
            Ok(state) => state,
            Err(error) => {
                return Ok(Some(InterruptedCapture {
                    session,
                    transcript,
                    title: string(&row, "title")?.to_owned().into(),
                    retained,
                    retries_next_launch: true,
                    result: Err(error),
                }));
            }
        };
        let is_orphan_candidate = match primary_state {
            RecoveryTargetState::LockedSession => {
                tracing::info!(
                    session_id = %session.0,
                    "deferring interrupted capture recovery for locked note"
                );
                return Ok(None);
            }
            RecoveryTargetState::ForeignTranscript => {
                return Ok(Some(InterruptedCapture {
                    session,
                    transcript,
                    title: string(&row, "title")?.to_owned().into(),
                    retained,
                    retries_next_launch: true,
                    result: Err(ServiceError::Conflict),
                }));
            }
            RecoveryTargetState::DeletedSession => true,
            RecoveryTargetState::DeletedTranscript => {
                match check_inherited_targets(runtime, &session, &inherited).await {
                    Ok(InheritedTargetsState::LockedSession) => {
                        tracing::info!(
                            session_id = %session.0,
                            "deferring interrupted capture recovery for locked note"
                        );
                        return Ok(None);
                    }
                    Ok(InheritedTargetsState::DeletedSession | InheritedTargetsState::NoneLive) => {
                        true
                    }
                    Ok(InheritedTargetsState::HasLive) => false,
                    Ok(InheritedTargetsState::HasConflict) => {
                        return Ok(Some(InterruptedCapture {
                            session,
                            transcript,
                            title: string(&row, "title")?.to_owned().into(),
                            retained,
                            retries_next_launch: true,
                            result: Err(ServiceError::Conflict),
                        }));
                    }
                    Err(error) => {
                        return Ok(Some(InterruptedCapture {
                            session,
                            transcript,
                            title: string(&row, "title")?.to_owned().into(),
                            retained,
                            retries_next_launch: true,
                            result: Err(error),
                        }));
                    }
                }
            }
            RecoveryTargetState::Present | RecoveryTargetState::MissingTranscript => false,
        };
        if !is_orphan_candidate {
            break;
        }
        let cleanup_result = {
            let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;
            discard_orphaned(
                runtime,
                vault,
                session.clone(),
                transcript.clone(),
                &inherited,
            )
            .await
        };
        match cleanup_result {
            Ok(OrphanCleanupOutcome::Cleaned(reason)) => {
                tracing::info!(
                    session_id = %session.0,
                    transcript_id = %transcript,
                    reason,
                    "discarded orphaned interrupted capture marker"
                );
                return Ok(None);
            }
            Ok(OrphanCleanupOutcome::Deferred) => {
                tracing::info!(
                    session_id = %session.0,
                    "deferring interrupted capture cleanup while note deletion can still be undone"
                );
                return Ok(None);
            }
            Ok(OrphanCleanupOutcome::Aborted) => {
                tracing::info!(
                    session_id = %session.0,
                    "aborted orphaned interrupted capture cleanup after session state changed"
                );
                if attempt == 1 {
                    return Ok(None);
                }
            }
            Err(error) => {
                return Ok(Some(InterruptedCapture {
                    session,
                    transcript,
                    title: string(&row, "title")?.to_owned().into(),
                    retained,
                    retries_next_launch: true,
                    result: Err(error),
                }));
            }
        }
    }
    if finished && retained && inherited.is_empty() {
        let settled = settle_finished(
            runtime,
            vault,
            activities,
            &session,
            &primary,
            untranscribed,
            finished_offset,
        )
        .await;
        if !matches!(settled, Ok(false)) {
            return Ok(Some(InterruptedCapture {
                session,
                transcript,
                title: string(&row, "title")?.to_owned().into(),
                retained,
                retries_next_launch: true,
                result: settled.map(|_| ()),
            }));
        }
    }
    if failed_build.as_deref() == Some(crate::platform::package::VERSION) {
        if notice_pending {
            return Ok(Some(InterruptedCapture {
                session,
                transcript,
                title: string(&row, "title")?.to_owned().into(),
                retained,
                retries_next_launch: false,
                result: Err(failure("The previous transcription attempt failed.")),
            }));
        }
        tracing::info!(
            session_id = %session.0,
            "leaving interrupted capture that this build can't recover"
        );
        return Ok(None);
    }
    let mut failed_kind = None;
    let result = async {
        let directory = session_directory(vault, &session)?;
        remove_derived_audio(&directory).await?;
        let store = TranscriptStore(runtime.clone());
        let mut prepared = HashSet::new();
        let mut deleted_targets = HashSet::new();
        match primary_state {
            RecoveryTargetState::Present => {
                store.fold(primary.transcript.clone())?.receive().await?;
                prepared.insert(primary.transcript.clone());
            }
            RecoveryTargetState::DeletedTranscript => {
                deleted_targets.insert(primary.transcript.clone());
            }
            _ => {}
        }
        let recovery = Recovery::default();
        let earliest_ms = earliest.max(0) as u64;
        let mut failed_chunks = HashSet::new();
        // Audio recorded without transcription needs no provider: its chunks go once the archive
        // holding them is cataloged.
        let mut audio_only_chunks = Vec::new();
        let mut first_chunk_ms = BTreeMap::new();
        let mut deferred_error: Option<TranscriptionError> = None;
        let mut cursor: Option<(u64, u64)> = None;
        loop {
            let chunks = Recovery::chunks_after(directory.clone(), cursor).await?;
            if chunks.is_empty() {
                break;
            }
            for chunk in chunks {
                cursor = Some((chunk.capture_started_at, chunk.start_ms));
                if chunk.capture_started_at < earliest_ms {
                    release(&directory, chunk.id).await?;
                    continue;
                }
                if failed_chunks.contains(&chunk.id) {
                    continue;
                }
                match resolve_chunk_target(&chunk, &primary, &inherited) {
                    Some(target) if deleted_targets.contains(&target.transcript) => {
                        release(&directory, chunk.id).await?;
                    }
                    Some(CaptureTarget {
                        audio_only: Some(offset),
                        retained: true,
                        ..
                    }) => {
                        let first = first_chunk_ms
                            .entry(chunk.capture_started_at)
                            .or_insert(chunk.start_ms);
                        *first = (*first).min(chunk.start_ms);
                        audio_only_chunks.push((*offset, chunk));
                    }
                    Some(target) if target.transcript == primary.transcript => {
                        if !prepared.contains(&target.transcript) {
                            match ensure_recovery_transcript_ready(
                                runtime, &store, &session, target,
                            )
                            .await?
                            {
                                TargetReady::Ready => {
                                    prepared.insert(target.transcript.clone());
                                }
                                TargetReady::Deleted => {
                                    deleted_targets.insert(target.transcript.clone());
                                    release(&directory, chunk.id).await?;
                                    continue;
                                }
                            }
                        }
                        let gap = chunk_interval(&chunk, target.started);
                        recovery
                            .repair(
                                &store,
                                session.clone(),
                                target.transcript.clone(),
                                chunk,
                                vec![gap],
                                resolver,
                            )
                            .await
                            .map_err(|failed| {
                                failed_kind = failed.kind;
                                failed.error
                            })?;
                    }
                    Some(target) => {
                        let chunk_id = chunk.id.clone();
                        let target_transcript = target.transcript.clone();
                        let mut target_deleted = false;
                        let outcome = async {
                            if !prepared.contains(&target.transcript) {
                                match ensure_recovery_transcript_ready(
                                    runtime, &store, &session, target,
                                )
                                .await?
                                {
                                    TargetReady::Ready => {
                                        prepared.insert(target.transcript.clone());
                                    }
                                    TargetReady::Deleted => {
                                        target_deleted = true;
                                        return Ok(release(&directory, chunk.id).await?);
                                    }
                                }
                            }
                            let gap = chunk_interval(&chunk, target.started);
                            recovery
                                .repair(
                                    &store,
                                    session.clone(),
                                    target.transcript.clone(),
                                    chunk,
                                    vec![gap],
                                    resolver,
                                )
                                .await
                        }
                        .await;
                        if target_deleted {
                            deleted_targets.insert(target_transcript);
                        }
                        if let Err(error) = outcome {
                            deferred_error.get_or_insert(error);
                            failed_chunks.insert(chunk_id);
                        }
                    }
                    None => {
                        deferred_error.get_or_insert_with(|| {
                            failure(
                                "Audio from an earlier interrupted recording in this note can't be recovered here.",
                            )
                            .into()
                        });
                        failed_chunks.insert(chunk.id);
                    }
                }
            }
        }
        if let Some(failed) = deferred_error {
            failed_kind = failed.kind;
            return Err(failed.error);
        }
        // Drop unreadable partials belonging to already-deleted targets before deciding whether
        // live recovery audio is still unresolved or ready for "Don't save" audio deletion.
        let mut unresolved = unreadable_partial(
            runtime,
            &session,
            directory.clone(),
            primary.clone(),
            inherited.clone(),
            &prepared,
            &mut deleted_targets,
        )
        .await?;
        let primary_deleted = deleted_targets.contains(&primary.transcript);
        if !unresolved {
            if primary_deleted {
                // When the primary capture's transcript was deleted/replaced, ownership of the
                // current primary recording is unknown (for example a replacement upload), so
                // preserve it and only clean up recovery-owned artifacts.
                let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;
                cleanup_recovery_artifacts(directory.clone(), false).await?;
            } else if !retain_archive {
                // "Don't save" audio goes only once every chunk is transcribed.
                // Invalidate any in-flight restore before unlinking local audio.
                let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;
                let target_sha = super::upload::resolve_session_audio_eviction_sha(
                    runtime,
                    directory.clone(),
                    session.clone(),
                )
                .await?;
                if let Some(ref sha) = target_sha {
                    super::upload::begin_session_audio_unlink(
                        runtime,
                        session.clone(),
                        sha.clone(),
                    )
                    .await?;
                }
                let deleted = delete_transcribed(directory.clone(), target_sha.clone()).await?;
                if deleted && let Some(sha) = target_sha {
                    super::upload::finish_session_audio_unlink(runtime, session.clone(), sha)
                        .await?;
                }
                unresolved = !deleted;
            }
        }
        if unresolved {
            return Err(failure(
                "Unreadable audio from the interrupted recording is kept until you discard it.",
            ));
        }
        if !primary_deleted {
            if retain_archive {
                let _ = remove_delete_on_stop(directory.clone()).await?;
            }
            let settles_retained_archive = retained
                || inherited
                    .iter()
                    .any(|target| target.retained && !deleted_targets.contains(&target.transcript));
            if settles_retained_archive {
                let cataloged =
                    catalog_retained_archive(runtime, vault, &session, &directory, untranscribed)
                        .await;
                if let Err(catalog_error) = &cataloged {
                    tracing::error!(
                        session_id = %session.0,
                        error = %catalog_error,
                        "failed to catalog recovered audio"
                    );
                }
                if untranscribed || !audio_only_chunks.is_empty() {
                    // Until its archive is cataloged, the chunks are this audio's only copy.
                    match cataloged {
                        Ok(true) => {
                            let archived_ms = archived_ms(vault, &session, &directory).await?;
                            // Startup turns an unfinished part into a chunk that can run past
                            // what the archive saved. An attempt whose chunks the archive doesn't
                            // all cover keeps every one, so a retry measures from the same first
                            // chunk.
                            let uncovered: HashSet<u64> = audio_only_chunks
                                .iter()
                                .filter(|(offset, chunk)| {
                                    let first_ms = first_chunk_ms
                                        .get(&chunk.capture_started_at)
                                        .copied()
                                        .unwrap_or(chunk.start_ms);
                                    let archive_end = offset
                                        .saturating_add(chunk.end_ms.saturating_sub(first_ms));
                                    archived_ms.is_none_or(|archived| archive_end > archived)
                                })
                                .map(|(_, chunk)| chunk.capture_started_at)
                                .collect();
                            for (offset, chunk) in std::mem::take(&mut audio_only_chunks) {
                                if uncovered.contains(&chunk.capture_started_at) {
                                    audio_only_chunks.push((offset, chunk));
                                } else {
                                    release(&directory, chunk.id).await?;
                                }
                            }
                        }
                        Ok(false) if audio_only_chunks.is_empty() => {}
                        _ => {
                            return Err(failure(
                                "Audio from the interrupted recording is kept until it can be saved.",
                            ));
                        }
                    }
                }
                // Settle any existing `processing` primary audio catalog row even when the local
                // recording is absent or ignored, so completed transcript recovery never leaves a
                // previously cataloged row stuck in `processing`.
                super::upload::mark_session_audio_transcription_complete(runtime, session.clone())
                    .await?;
            }
            if !audio_only_chunks.is_empty() {
                return Err(failure(
                    "Audio from the interrupted recording is kept until it can be saved.",
                ));
            }
        }
        let extra_transcripts: Vec<Arc<str>> = prepared
            .iter()
            .cloned()
            .chain(inherited.iter().map(|target| target.transcript.clone()))
            .filter(|id| id != &primary.transcript)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !extra_transcripts.is_empty() {
            let session = session.clone();
            runtime
                .submit(move |services| async move {
                    let statements = extra_transcripts
                        .into_iter()
                        .map(|transcript| {
                            statement(
                                "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST(unixepoch('now') * 1000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                                vec![json!(transcript), json!(session)],
                                None,
                            )
                        })
                        .collect();
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)?;
                    Ok(())
                })?
                .receive()
                .await?;
        }
        finalize_marker(
            runtime,
            session.clone(),
            primary.transcript.clone(),
            FinalizeMarkerOptions {
                extra_closed_transcript: None,
                primary_transcript: if primary_deleted {
                    PrimaryTranscriptClose::Skip
                } else if prepared.contains(&primary.transcript) {
                    PrimaryTranscriptClose::RequirePresent
                } else {
                    PrimaryTranscriptClose::CloseIfPresent
                },
                discard_processing_audio: false,
                require_marker: true,
            },
        )
        .await
    }
    .await;
    let retries_next_launch = match failed_kind
        .filter(|kind: &BatchFailureKind| !crate::telemetry::is_retryable(kind.as_str()))
    {
        Some(kind) => !record_repair_failure(runtime, &session, &transcript, kind).await,
        None => true,
    };
    Ok(Some(InterruptedCapture {
        session,
        transcript,
        title: string(&row, "title")?.to_owned().into(),
        retained,
        retries_next_launch,
        result,
    }))
}

async fn remove_derived_audio(directory: &Path) -> Result<usize> {
    let recovery = directory.join(RECOVERY_DIR);
    tokio::task::spawn_blocking(move || remove_derived_recovery_audio(&recovery))
        .await
        .map_err(failure)?
        .map_err(failure)
}

async fn settle_finished(
    runtime: &RuntimeHandle,
    vault: &Path,
    activities: &Activities,
    session: &SessionId,
    primary: &CaptureTarget,
    untranscribed: bool,
    offset: Option<u64>,
) -> Result<bool> {
    let directory = session_directory(vault, session)?;
    let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;
    remove_derived_audio(&directory).await?;
    let kept = || failure("Audio from the interrupted recording is kept until it can be saved.");
    if has_partial(&directory).await? {
        return Err(kept());
    }
    let mut chunks = Vec::new();
    let mut cursor = None;
    loop {
        let page = Recovery::chunks_after(directory.clone(), cursor).await?;
        let Some(last) = page.last() else {
            break;
        };
        cursor = Some((last.capture_started_at, last.start_ms));
        chunks.extend(page);
    }
    let Some(first) = chunks.first() else {
        return Ok(false);
    };
    let offset = offset.ok_or_else(kept)?;
    let stamp = i64::try_from(first.capture_started_at).map_err(|_| kept())?;
    if resolve_chunk_target(first, primary, &[]).is_none()
        || stamp > primary.started.saturating_add(60_000)
        || chunks
            .iter()
            .any(|chunk| chunk.capture_started_at != first.capture_started_at)
    {
        return Err(kept());
    }
    let (root, id, archive) = (
        vault.to_path_buf(),
        session.clone(),
        directory.join("audio.mp3"),
    );
    let (archive, chunks) = tokio::task::spawn_blocking(move || {
        let archive = super::retention::validate_session_audio_path(&root, &id, &archive).ok()?;
        archive_matches_chunks(&archive, offset, &chunks)?;
        Some((archive, chunks))
    })
    .await
    .map_err(failure)?
    .ok_or_else(kept)?;
    super::upload::catalog_session_audio_file(runtime, archive, session.clone(), untranscribed)
        .await?;
    for chunk in chunks {
        release(&directory, chunk.id).await?;
    }
    cleanup_recovery_artifacts(directory.clone(), false).await?;
    super::upload::mark_session_audio_transcription_complete(runtime, session.clone()).await?;
    finalize_marker(
        runtime,
        session.clone(),
        primary.transcript.clone(),
        FinalizeMarkerOptions {
            extra_closed_transcript: None,
            primary_transcript: PrimaryTranscriptClose::CloseIfPresent,
            discard_processing_audio: false,
            require_marker: true,
        },
    )
    .await?;
    Ok(true)
}

fn archive_matches_chunks(path: &Path, offset: u64, chunks: &[RecoveryAudioChunk]) -> Option<()> {
    use anlg_audio_utils::{Source, source_from_path};

    let mut archive = source_from_path(path).ok()?;
    let rate = u32::from(archive.sample_rate());
    let channels = u16::from(archive.channels());
    let samples = |ms: u64| {
        usize::try_from(u128::from(ms) * u128::from(rate) / 1000 * u128::from(channels)).ok()
    };
    let mut cursor = 0;
    for chunk in chunks {
        if !std::fs::symlink_metadata(&chunk.path).ok()?.is_file() {
            return None;
        }
        let audio = source_from_path(&chunk.path).ok()?;
        if audio.sample_rate() != archive.sample_rate() || audio.channels() != archive.channels() {
            return None;
        }
        let start = samples(offset.checked_add(chunk.start_ms)?)?;
        let end = samples(offset.checked_add(chunk.end_ms)?)?;
        let gap = start.checked_sub(cursor)?;
        let overlap = samples(chunk.start_ms.checked_sub(chunk.audio_start_ms)?)?;
        if end <= start || archive.by_ref().take(gap).count() != gap {
            return None;
        }
        let mut audio = audio.skip(overlap);
        for _ in start..end {
            if archive.next()? != audio.next()? {
                return None;
            }
        }
        cursor = end;
    }
    Some(())
}

async fn has_partial(directory: &Path) -> Result<bool> {
    let recovery = directory.join(RECOVERY_DIR);
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let entries = match std::fs::read_dir(recovery) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "part")
                && entry.metadata()?.len() > 0
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

/// Notes on the pending marker that this build's recovery failed in a way trying again can't fix,
/// so its later launches leave the recording as it is instead of failing the same way again.
async fn record_repair_failure(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
    kind: BatchFailureKind,
) -> bool {
    let (key, transcript) = (
        format!("capture_lifecycle_pending:{}", session.0),
        transcript.clone(),
    );
    let failed = json!({
        "code": kind.as_str(),
        "appVersion": crate::platform::package::VERSION,
        "noticePending": true,
    });
    let recorded = async {
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute_transaction(vec![statement(
                        "UPDATE app_settings SET value_json = json_set(value_json, '$.repairFailure', json(?)) WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ?",
                        vec![json!(failed.to_string()), json!(key), json!(transcript)],
                        None,
                    )])
                    .await
                    .map_err(failure)?;
                Ok(())
            })?
            .receive()
            .await
    }
    .await;
    if let Err(error) = &recorded {
        tracing::error!(
            session_id = %session.0,
            %error,
            "failed to record an interrupted capture recovery failure"
        );
    }
    recorded.is_ok()
}

pub async fn acknowledge_notice(
    runtime: &RuntimeHandle,
    activities: &Activities,
    session: SessionId,
    transcript: Arc<str>,
) -> Result<()> {
    let activity = activities.acquire(session.clone())?;
    runtime
        .submit(move |services| async move {
            let _activity = activity;
            services
                .executor
                .execute_transaction(vec![statement(
                    "UPDATE app_settings SET value_json = json_remove(value_json, '$.repairFailure.noticePending') \
                     WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ? \
                     AND json_extract(value_json, '$.repairFailure.appVersion') = ? \
                     AND json_extract(value_json, '$.repairFailure.noticePending') = 1",
                    vec![
                        json!(format!("capture_lifecycle_pending:{}", session.0)),
                        json!(transcript),
                        json!(crate::platform::package::VERSION),
                    ],
                    None,
                )])
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

async fn archived_ms(vault: &Path, session: &SessionId, directory: &Path) -> Result<Option<u64>> {
    let (vault, session, directory) = (
        vault.to_path_buf(),
        session.clone(),
        directory.to_path_buf(),
    );
    tokio::task::spawn_blocking(move || {
        let path = anlg_fs_sync_core::audio::path(&directory)?;
        let path = super::retention::validate_session_audio_path(&vault, &session, &path).ok()?;
        super::playback::decode_waveform(&path)
            .ok()
            .map(|(_, duration)| duration.as_millis() as u64)
    })
    .await
    .map_err(failure)
}

/// Catalogs a session's retained archive, flagged when it holds audio recorded without
/// transcription. False when there is no valid archive.
async fn catalog_retained_archive(
    runtime: &RuntimeHandle,
    vault: &Path,
    session: &SessionId,
    directory: &Path,
    untranscribed: bool,
) -> Result<bool> {
    let (audio_dir, vault_for_audio, session_for_audio) = (
        directory.to_path_buf(),
        vault.to_path_buf(),
        session.clone(),
    );
    let validated_audio = match tokio::task::spawn_blocking(move || {
        let Some(raw_path) = anlg_fs_sync_core::audio::path(&audio_dir) else {
            return Ok(None);
        };
        super::retention::validate_session_audio_path(
            &vault_for_audio,
            &session_for_audio,
            &raw_path,
        )
        .map(Some)
    })
    .await
    .map_err(failure)?
    {
        Ok(validated) => validated,
        Err(validation_error) => {
            tracing::error!(
                session_id = %session.0,
                error = %validation_error,
                "ignoring invalid or symlinked recovered audio path"
            );
            None
        }
    };
    let Some(validated_path) = validated_audio else {
        return Ok(false);
    };
    super::upload::catalog_session_audio_file(
        runtime,
        validated_path,
        session.clone(),
        untranscribed,
    )
    .await?;
    Ok(true)
}

/// Cleans up an orphaned recovery marker whose note or transcript was deleted/replaced.
/// Callers must hold the per-session audio lock. Revalidates the pending-deletion hold epoch and
/// SQLite deletion state under that lock so a concurrent Undo restore is never wiped.
/// Because the marker does not record a primary recording version, current primary recordings
/// (such as a newer uploaded audio file) are preserved; only recovery-owned artifacts and the
/// stale marker row are removed.
async fn discard_orphaned(
    runtime: &RuntimeHandle,
    vault: &Path,
    session: SessionId,
    transcript: Arc<str>,
    inherited: &[CaptureTarget],
) -> Result<OrphanCleanupOutcome> {
    let reason = match revalidate_orphaned(runtime, &session, &transcript, inherited).await? {
        OrphanRevalidation::Orphaned(reason) => reason,
        OrphanRevalidation::Deferred => return Ok(OrphanCleanupOutcome::Deferred),
        OrphanRevalidation::NotOrphaned => return Ok(OrphanCleanupOutcome::Aborted),
    };
    discard_recovery_artifacts_and_marker(runtime, vault, session, transcript, false).await?;
    Ok(OrphanCleanupOutcome::Cleaned(reason))
}

/// Removes only recovery-owned artifacts and the matching pending marker row without touching
/// primary recordings of unknown ownership or transcripts owned by another note.
async fn discard_recovery_artifacts_and_marker(
    runtime: &RuntimeHandle,
    vault: &Path,
    session: SessionId,
    transcript: Arc<str>,
    require_marker: bool,
) -> Result<()> {
    let directory = session_directory(vault, &session)?;
    cleanup_recovery_artifacts(directory, true).await?;
    finalize_marker(
        runtime,
        session,
        transcript,
        FinalizeMarkerOptions {
            extra_closed_transcript: None,
            primary_transcript: PrimaryTranscriptClose::Skip,
            discard_processing_audio: false,
            require_marker,
        },
    )
    .await
}

async fn cleanup_recovery_artifacts(directory: PathBuf, remove_recovery_dir: bool) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        if std::fs::symlink_metadata(&directory)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(failure("Refusing audio cleanup through a symlink."));
        }
        let recovery_dir = directory.join(RECOVERY_DIR);
        if remove_recovery_dir {
            match std::fs::remove_dir_all(&recovery_dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                result => result.map_err(failure)?,
            }
        } else {
            match std::fs::remove_dir(&recovery_dir) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => return Err(failure(error)),
            }
        }
        match std::fs::remove_file(directory.join(DELETE_ON_STOP)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(failure),
        }
    })
    .await
    .map_err(failure)?
}

async fn pending_marker(
    runtime: &RuntimeHandle,
    session: &SessionId,
) -> Result<Option<ParsedMarker>> {
    let session = session.clone();
    runtime
        .submit(move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id = ?".into(),
                    vec![json!(format!("capture_lifecycle_pending:{}", session.0))],
                )
                .await
                .map_err(failure)?;
            let Some(row) = rows.first() else {
                return Ok(None);
            };
            Ok(parse_marker_row(row).ok())
        })?
        .receive()
        .await
}

fn recovery_marker(
    session: &SessionId,
    target: &CaptureTarget,
    inherited: &[CaptureTarget],
    retained: bool,
    preserve_existing_archive: bool,
    untranscribed: bool,
) -> serde_json::Value {
    let mut marker = json!({
        "version": 1,
        "chunkedAudio": true,
        "retainAudio": retained,
        "phase": "capturing",
        "sessionId": session,
        "transcriptId": target.transcript.as_ref(),
        "startedAt": target.started,
        "createdAt": target.created_at.as_deref().unwrap_or_default(),
        "audioOffsetMs": target.audio_only.unwrap_or(0),
        "preserveExistingTranscript": true,
        "ownerUserId": target.owner_user_id.as_str(),
        "memo": target.memo.as_str(),
        "provider": target.provider.as_str(),
        "model": target.model.as_str(),
    });
    if preserve_existing_archive {
        marker["preserveExistingArchive"] = json!(true);
    }
    if untranscribed {
        marker["untranscribedAudio"] = json!(true);
    }
    if target.audio_only.is_some() {
        marker["audioOnly"] = json!(true);
    }
    if target.exact_chunk_stamp {
        marker["exactChunkStamp"] = json!(true);
    }
    if target.allow_legacy_pre_start {
        marker["legacyPreStartWindow"] = json!(true);
    }
    if !inherited.is_empty() {
        marker["inheritedCaptures"] =
            json!(inherited.iter().map(target_marker).collect::<Vec<_>>());
    }
    marker
}

fn discard_processing_audio_statement(
    session: &SessionId,
) -> anlg_db_execute::TransactionStatement {
    // Move a cataloged retained recording out of `processing` without implying complete
    // transcription so age-based retention can expire it after recovery is discarded. Audio
    // recorded without transcription in the same archive still waits to be transcribed.
    statement(
        "UPDATE session_attachments \
         SET metadata_json = json_set( \
             CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, \
             '$.transcript_status', \
             'discarded' \
         ), \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE id = ? \
           AND session_id = ? \
           AND source_type = 'session_audio' \
           AND source_id = 'primary' \
           AND deleted_at IS NULL \
           AND json_valid(metadata_json) \
           AND json_extract(metadata_json, '$.transcript_status') = 'processing' \
           AND json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio') IS NULL",
        vec![
            json!(format!("session-audio:{}", session.0)),
            json!(session),
        ],
        None,
    )
}

async fn replace_marker(
    runtime: &RuntimeHandle,
    session: &SessionId,
    marker: serde_json::Value,
    discarded_transcript: Option<&Arc<str>>,
    discard_processing_audio: bool,
) -> Result<()> {
    let session = session.clone();
    let value_json = marker.to_string();
    let discarded_transcript = discarded_transcript.cloned();
    runtime
        .submit(move |services| async move {
            let mut statements = vec![statement(
                "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                vec![json!(format!("capture_lifecycle_pending:{}", session.0)), json!(value_json)],
                Some(1),
            )];
            if let Some(transcript) = discarded_transcript {
                // The discarded attempt keeps its saved transcript; close it so later recovery
                // does not leave it unfinished.
                statements.push(statement(
                    "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST(unixepoch('now') * 1000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                    vec![json!(transcript), json!(&session.0)],
                    None,
                ));
            }
            if discard_processing_audio {
                statements.push(discard_processing_audio_statement(&session));
            }
            services.executor.execute_transaction(statements).await.map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await
}

/// Parses a recovery chunk (`.mp3`, 4 numeric fields) or partial (`.part`, 3 numeric fields)
/// filename into `(capture_started_at, is_partial)`.
pub(super) fn parse_chunk_name(name: &str) -> Option<(u64, bool)> {
    let (stem, expected_parts, is_part) = if let Some(stem) = name.strip_suffix(".mp3") {
        (stem, 4, false)
    } else {
        (name.strip_suffix(".part")?, 3, true)
    };
    let mut parts = stem.split('-');
    let capture_started_at = parts.next()?.parse::<u64>().ok()?;
    let mut count = 1;
    for part in parts {
        part.parse::<u64>().ok()?;
        count += 1;
    }
    (count == expected_parts).then_some((capture_started_at, is_part))
}

async fn discard_target_chunks(
    directory: &Path,
    primary: &CaptureTarget,
    inherited: &[CaptureTarget],
    target_transcript: &Arc<str>,
    remove_stop_marker: bool,
) -> Result<()> {
    let recovery_dir = directory.join(RECOVERY_DIR);
    let stop_marker = directory.join(DELETE_ON_STOP);
    let primary = primary.clone();
    let inherited = inherited.to_vec();
    let target_transcript = target_transcript.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        // Scan the whole directory, not the recorder's bounded 128-chunk page: chunks owned by
        // preserved attempts can fill that page and hide the discarded attempt's later chunks.
        let mut paths = Vec::new();
        match std::fs::read_dir(&recovery_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if !entry.file_type()?.is_file() {
                        continue;
                    }
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let Some((capture_started_at, _)) = parse_chunk_name(name) else {
                        continue;
                    };
                    let chunk = RecoveryAudioChunk {
                        id: name.to_owned(),
                        path: path.to_string_lossy().into_owned(),
                        capture_started_at,
                        start_ms: 0,
                        end_ms: 0,
                        audio_start_ms: 0,
                    };
                    if resolve_chunk_target(&chunk, &primary, &inherited)
                        .is_some_and(|target| target.transcript == target_transcript)
                    {
                        paths.push(path);
                    }
                }
            }
        }
        for path in paths {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if remove_stop_marker {
            // A retained or promoted capture owns the shared archive now, so a discarded
            // "Don't save" attempt must not make a later cleanup delete it.
            match std::fs::remove_file(stop_marker) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

async fn has_any_recovery_audio(directory: &Path) -> Result<bool> {
    let recovery_dir = directory.join(RECOVERY_DIR);
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let entries = match std::fs::read_dir(&recovery_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
            Ok(entries) => entries,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some((_, is_part)) = parse_chunk_name(&name) else {
                continue;
            };
            if !is_part || entry.metadata()?.len() > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

async fn transcript_is_ended(
    runtime: &RuntimeHandle,
    session: &SessionId,
    transcript: &Arc<str>,
) -> Result<bool> {
    let session = session.clone();
    let transcript = transcript.clone();
    runtime
        .submit(move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT ended_at_ms FROM transcripts WHERE id = ? AND session_id = ? AND deleted_at IS NULL".into(),
                    vec![json!(transcript), json!(session)],
                )
                .await
                .map_err(failure)?;
            Ok(rows
                .first()
                .is_some_and(|row| !row["ended_at_ms"].is_null()))
        })?
        .receive()
        .await
}

async fn discard_all_session_recovery_files(
    runtime: &RuntimeHandle,
    session: &SessionId,
    directory: PathBuf,
    keep_archive: bool,
) -> Result<()> {
    let target_sha = if !keep_archive {
        let sha = super::upload::resolve_session_audio_eviction_sha(
            runtime,
            directory.clone(),
            session.clone(),
        )
        .await?;
        if let Some(ref sha) = sha {
            super::upload::begin_session_audio_unlink(runtime, session.clone(), sha.clone())
                .await?;
        }
        sha
    } else {
        None
    };
    let unlink_sha = target_sha.clone();
    tokio::task::spawn_blocking(move || {
        if !keep_archive {
            return super::retention::unlink_session_audio_version(
                &directory,
                unlink_sha.as_deref(),
            )
            .map(|_| ());
        }
        // A retained capture keeps its recording; only its recovery chunks, partials, and any
        // stale stop marker go.
        match std::fs::remove_dir_all(directory.join(RECOVERY_DIR)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failure(error)),
            Ok(()) => {}
        }
        match std::fs::remove_file(directory.join(DELETE_ON_STOP)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(failure),
        }
    })
    .await
    .map_err(failure)??;
    if let Some(sha) = target_sha {
        super::upload::finish_session_audio_unlink(runtime, session.clone(), sha).await?;
    }
    Ok(())
}

/// Returns true when any recovery chunk or nonempty partial belonging to an inherited capture
/// remains on disk, scanning the entire recovery directory without the 128-entry page limit.
pub(super) async fn has_inherited_recovery_audio(
    directory: &Path,
    earliest: u64,
    primary: &CaptureTarget,
    inherited: &[CaptureTarget],
) -> Result<bool> {
    let recovery_dir = directory.join(RECOVERY_DIR);
    let primary = primary.clone();
    let inherited = inherited.to_vec();
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let entries = match std::fs::read_dir(&recovery_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
            Ok(entries) => entries,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some((capture_started_at, is_part)) = parse_chunk_name(name) else {
                continue;
            };
            if is_part && entry.metadata()?.len() == 0 {
                continue;
            }
            if capture_started_at < earliest {
                continue;
            }
            let chunk = RecoveryAudioChunk {
                id: name.to_owned(),
                path: path.to_string_lossy().into_owned(),
                capture_started_at,
                start_ms: 0,
                end_ms: 0,
                audio_start_ms: 0,
            };
            if resolve_chunk_target(&chunk, &primary, &inherited)
                .is_some_and(|target| target.transcript.as_ref() != primary.transcript.as_ref())
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

/// Gives up on an interrupted capture whose recovery can't succeed: its unrecovered chunks go
/// (all audio for "Don't save"), and the marker is finalized so the note can record again.
pub async fn discard(
    runtime: &RuntimeHandle,
    vault: &Path,
    session: SessionId,
    transcript: Arc<str>,
    retained: bool,
    activities: Activities,
) -> Result<()> {
    let _activity = match activities.acquire(session.clone()) {
        Ok(activity) => activity,
        Err(ServiceError::Busy) => {
            return Err(failure(
                "This note is recording; stop it before discarding the interrupted audio.",
            ));
        }
        Err(error) => return Err(error),
    };
    let _audio_guard = activities.lock_session_audio(session.0.as_ref()).await;
    let Some(marker) = pending_marker(runtime, &session).await? else {
        return Err(failure(
            "This recording's recovery state changed; its audio was left untouched.",
        ));
    };
    // A newer retry demotes an earlier pending attempt into `inheritedCaptures`, so match the
    // requested transcript across both primary and inherited targets and reject stale actions
    // that match neither.
    if marker.session.0.as_ref() != session.0.as_ref() {
        return Err(failure(
            "This recording's recovery state changed; its audio was left untouched.",
        ));
    }
    let directory = session_directory(vault, &session)?;
    if marker.primary.transcript.as_ref() == transcript.as_ref() {
        if marker.retained != retained {
            return Err(failure(
                "This recording's recovery state changed; its audio was left untouched.",
            ));
        }
        let target_state = check_transcript(runtime, &session, &transcript).await?;
        let primary_unowned = matches!(
            target_state,
            RecoveryTargetState::DeletedTranscript | RecoveryTargetState::ForeignTranscript
        );
        if marker.inherited.is_empty() {
            if target_state == RecoveryTargetState::DeletedSession || primary_unowned {
                return discard_recovery_artifacts_and_marker(
                    runtime, vault, session, transcript, true,
                )
                .await;
            }
            let keep_archive = retained || marker.preserve_existing_archive;
            // A kept archive of audio recorded without transcription stays flagged, so
            // retention never expires it.
            if marker.untranscribed && keep_archive {
                catalog_retained_archive(runtime, vault, &session, &directory, true).await?;
            }
            discard_all_session_recovery_files(runtime, &session, directory, keep_archive).await?;
            // Only a discarded retained attempt may mark a `processing` primary attachment
            // `discarded`; `preserve_existing_archive` alone can protect an untranscribed upload.
            return finalize_marker(
                runtime,
                session,
                transcript,
                FinalizeMarkerOptions {
                    extra_closed_transcript: None,
                    primary_transcript: PrimaryTranscriptClose::CloseIfPresent,
                    discard_processing_audio: retained,
                    require_marker: true,
                },
            )
            .await;
        }
        if target_state == RecoveryTargetState::DeletedSession {
            return discard_recovery_artifacts_and_marker(
                runtime, vault, session, transcript, true,
            )
            .await;
        }
        if primary_unowned
            && matches!(
                check_inherited_targets(runtime, &session, &marker.inherited).await?,
                InheritedTargetsState::DeletedSession | InheritedTargetsState::NoneLive
            )
        {
            return discard_recovery_artifacts_and_marker(
                runtime, vault, session, transcript, true,
            )
            .await;
        }
        let mut remaining = marker.inherited.clone();
        // Sort oldest first before popping so we always promote the newest remaining target,
        // even if the stored marker was not sorted chronologically.
        remaining.sort_by_key(|target| target.started);
        let promoted = remaining.pop().expect("inherited is non-empty here");
        let remaining_retained =
            promoted.retained || remaining.iter().any(|target| target.retained);
        // The shared archive holds every pending attempt's audio, so keep it whenever any of them
        // — the discarded, promoted, or still-inherited attempts — was retained, or when the
        // primary transcript was deleted/replaced or owned by another note so ownership of the
        // current recording is unknown.
        let keep_archive =
            primary_unowned || retained || marker.preserve_existing_archive || remaining_retained;
        discard_target_chunks(
            &directory,
            &marker.primary,
            &marker.inherited,
            &marker.primary.transcript,
            keep_archive,
        )
        .await?;
        let preserve_archive = primary_unowned
            || marker.preserve_existing_archive
            || (keep_archive && !promoted.retained);
        let replacement = recovery_marker(
            &session,
            &promoted,
            &remaining,
            promoted.retained,
            preserve_archive,
            marker.untranscribed,
        );
        return replace_marker(
            runtime,
            &session,
            replacement,
            (!primary_unowned).then_some(&marker.primary.transcript),
            !primary_unowned && retained && !remaining_retained,
        )
        .await;
    }

    let Some(index) = marker
        .inherited
        .iter()
        .position(|target| target.transcript.as_ref() == transcript.as_ref())
    else {
        return Err(failure(
            "This recording's recovery state changed; its audio was left untouched.",
        ));
    };
    if marker.inherited[index].retained != retained {
        return Err(failure(
            "This recording's recovery state changed; its audio was left untouched.",
        ));
    }
    let target_state = check_transcript(runtime, &session, &transcript).await?;
    if target_state == RecoveryTargetState::DeletedSession {
        return discard_recovery_artifacts_and_marker(
            runtime,
            vault,
            session,
            marker.primary.transcript,
            true,
        )
        .await;
    }
    let target_unowned = matches!(
        target_state,
        RecoveryTargetState::DeletedTranscript | RecoveryTargetState::ForeignTranscript
    );
    let mut remaining = marker.inherited.clone();
    remaining.remove(index);
    let remaining_retained = marker.retained || remaining.iter().any(|target| target.retained);
    let keep_archive =
        target_unowned || retained || marker.preserve_existing_archive || remaining_retained;
    discard_target_chunks(
        &directory,
        &marker.primary,
        &marker.inherited,
        &transcript,
        keep_archive,
    )
    .await?;
    // If the discarded inherited attempt was the last unresolved audio and the primary retry
    // already finished cleanly, finalize the pending marker now rather than leaving an empty one.
    if remaining.is_empty()
        && transcript_is_ended(runtime, &session, &marker.primary.transcript).await?
        && !has_any_recovery_audio(&directory).await?
    {
        if marker.untranscribed && keep_archive {
            catalog_retained_archive(runtime, vault, &session, &directory, true).await?;
        }
        discard_all_session_recovery_files(runtime, &session, directory, keep_archive).await?;
        return finalize_marker(
            runtime,
            session,
            marker.primary.transcript,
            FinalizeMarkerOptions {
                extra_closed_transcript: (!target_unowned).then_some(transcript),
                primary_transcript: PrimaryTranscriptClose::CloseIfPresent,
                discard_processing_audio: (!target_unowned && retained) || marker.retained,
                require_marker: true,
            },
        )
        .await;
    }
    let preserve_archive =
        target_unowned || marker.preserve_existing_archive || (keep_archive && !marker.retained);
    let replacement = recovery_marker(
        &session,
        &marker.primary,
        &remaining,
        marker.retained,
        preserve_archive,
        marker.untranscribed,
    );
    replace_marker(
        runtime,
        &session,
        replacement,
        (!target_unowned).then_some(&transcript),
        !target_unowned && retained && !remaining_retained,
    )
    .await
}

/// The recorder's chunk directory, where it leaves a partial chunk it can't decode in place.
const RECOVERY_DIR: &str = "audio-recovery";

/// Whether a nonempty partial chunk the recorder couldn't decode is still waiting; recovery
/// can't transcribe it, so it isn't finished. Partial chunks belonging to already-deleted
/// transcripts are dropped so they do not block mixed recovery.
async fn unreadable_partial(
    runtime: &RuntimeHandle,
    session: &SessionId,
    directory: PathBuf,
    primary: CaptureTarget,
    inherited: Vec<CaptureTarget>,
    prepared: &HashSet<Arc<str>>,
    deleted_targets: &mut HashSet<Arc<str>>,
) -> Result<bool> {
    let partials = tokio::task::spawn_blocking(
        move || -> std::io::Result<Vec<(PathBuf, Option<Arc<str>>)>> {
            let entries = match std::fs::read_dir(directory.join(RECOVERY_DIR)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                entries => entries?,
            };
            let mut unreadable = Vec::new();
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let metadata = entry.metadata()?;
                if path
                    .extension()
                    .is_some_and(|extension| extension == "part")
                    && metadata.is_file()
                    && metadata.len() > 0
                    && anlg_audio_utils::source_from_path(&path).is_err()
                {
                    let target = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(parse_chunk_name)
                        .and_then(|(started, _)| i64::try_from(started).ok())
                        .and_then(|started| {
                            resolve_started_at_target(started, &primary, &inherited)
                        })
                        .map(|target| target.transcript.clone());
                    unreadable.push((path, target));
                }
            }
            Ok(unreadable)
        },
    )
    .await
    .map_err(failure)?
    .map_err(failure)?;

    let mut to_remove = Vec::new();
    let mut unresolved = false;
    for (path, target) in partials {
        let deleted = match target {
            Some(transcript) if deleted_targets.contains(&transcript) => true,
            Some(transcript) if prepared.contains(&transcript) => false,
            Some(transcript) => match check_transcript(runtime, session, &transcript).await? {
                RecoveryTargetState::DeletedTranscript => {
                    deleted_targets.insert(transcript);
                    true
                }
                RecoveryTargetState::Present | RecoveryTargetState::MissingTranscript => false,
                RecoveryTargetState::LockedSession
                | RecoveryTargetState::DeletedSession
                | RecoveryTargetState::ForeignTranscript => {
                    return Err(ServiceError::Conflict);
                }
            },
            None => false,
        };
        if deleted {
            to_remove.push(path);
        } else {
            unresolved = true;
        }
    }
    if !to_remove.is_empty() {
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            for path in to_remove {
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
            Ok(())
        })
        .await
        .map_err(failure)?
        .map_err(failure)?;
    }
    Ok(unresolved)
}

pub async fn release(directory: &Path, chunk: String) -> Result<()> {
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || acknowledge_recovery_chunk(&directory, &chunk))
        .await
        .map_err(failure)?
        .map_err(failure)
}

/// Deletes "Don't save" audio once no chunk awaits transcription; false while one still does.
pub async fn delete_transcribed(
    directory: PathBuf,
    expected_sha256: Option<String>,
) -> Result<bool> {
    tokio::task::spawn_blocking(move || {
        delete_transcribed_capture_audio_with(&directory, |dir| {
            anlg_fs_sync_core::audio::delete_version(dir, expected_sha256.as_deref()).map(|_| ())
        })
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

/// Removes the recorder's `.delete-audio-on-stop` marker so startup cleanup leaves the shared
/// archive alone. Returns true when the marker was present.
pub async fn remove_delete_on_stop(directory: PathBuf) -> Result<bool> {
    tokio::task::spawn_blocking(move || {
        let marker = directory.join(DELETE_ON_STOP);
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(failure)?
    .map_err(failure)
}

#[derive(Clone, Copy)]
enum PrimaryTranscriptClose {
    Skip,
    CloseIfPresent,
    RequirePresent,
}

struct FinalizeMarkerOptions {
    extra_closed_transcript: Option<Arc<str>>,
    primary_transcript: PrimaryTranscriptClose,
    discard_processing_audio: bool,
    require_marker: bool,
}

async fn finalize_marker(
    runtime: &RuntimeHandle,
    session: SessionId,
    transcript: Arc<str>,
    options: FinalizeMarkerOptions,
) -> Result<()> {
    runtime.submit(move |services| async move {
        let mut statements = Vec::new();
        if !matches!(options.primary_transcript, PrimaryTranscriptClose::Skip) {
            let expected = matches!(
                options.primary_transcript,
                PrimaryTranscriptClose::RequirePresent
            )
            .then_some(1);
            statements.push(statement(
                "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST(unixepoch('now') * 1000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                vec![json!(transcript), json!(session)],
                expected,
            ));
        }
        statements.push(statement(
            "DELETE FROM app_settings WHERE id = ? AND json_valid(value_json) AND json_extract(value_json, '$.transcriptId') = ?",
            vec![json!(format!("capture_lifecycle_pending:{}", session.0)), json!(transcript)],
            options.require_marker.then_some(1),
        ));
        if let Some(extra) = options.extra_closed_transcript {
            statements.push(statement(
                "UPDATE transcripts SET ended_at_ms = COALESCE(ended_at_ms, CAST(unixepoch('now') * 1000 AS INTEGER)) WHERE id = ? AND session_id = ? AND deleted_at IS NULL",
                vec![json!(extra), json!(session)],
                None,
            ));
        }
        if options.discard_processing_audio {
            statements.push(discard_processing_audio_statement(&session));
        }
        services.executor.execute_transaction(statements).await.map_err(failure)?;
        Ok(())
    })?.receive().await
}

pub fn chunk_interval(chunk: &RecoveryAudioChunk, started_at: i64) -> Interval {
    let offset = chunk.capture_started_at as i64 - started_at;
    Interval {
        start: chunk.start_ms as i64 + offset,
        end: chunk.end_ms as i64 + offset,
    }
}

struct BatchAdapter(CancellationToken);

impl BatchRuntime for BatchAdapter {
    fn emit(&self, _: BatchEvent) {}
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

const REPAIR_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(crate) const REPAIR_TIMED_OUT: &str =
    "Transcribing the interrupted recording took too long, so its audio is kept.";

#[derive(Clone)]
pub struct Recovery {
    pub cancellation: CancellationToken,
    generation: Arc<AtomicU64>,
    serial: Arc<Mutex<()>>,
    /// Window coverage of every chunk this capture's repairs transcribed on device.
    coverage: Arc<std::sync::Mutex<CoverageCounts>>,
    timeout: Duration,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            cancellation: CancellationToken::new(),
            generation: Arc::new(AtomicU64::new(0)),
            serial: Arc::new(Mutex::new(())),
            coverage: Arc::default(),
            timeout: REPAIR_TIMEOUT,
        }
    }
}

impl Recovery {
    #[cfg(test)]
    pub(super) fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            ..Self::default()
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub fn coverage(&self) -> Option<CoverageCounts> {
        let coverage = *self
            .coverage
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (coverage.windows > 0).then_some(coverage)
    }

    pub fn incident(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub async fn stop(&self) {
        self.cancellation.cancel();
        let _guard = self.serial.lock().await;
    }

    /// The oldest page of recovery chunks strictly after `after` (a `(capture_started_at,
    /// start_ms)` cursor). Advancing the cursor past examined entries keeps a full page of failed
    /// chunks from blocking later ones.
    pub async fn chunks_after(
        directory: PathBuf,
        after: Option<(u64, u64)>,
    ) -> Result<Vec<RecoveryAudioChunk>> {
        tokio::task::spawn_blocking(move || list_recovery_chunks_after(&directory, after))
            .await
            .map_err(failure)?
            .map_err(failure)
    }

    pub async fn repair(
        &self,
        store: &TranscriptStore,
        session: SessionId,
        transcript: Arc<str>,
        chunk: RecoveryAudioChunk,
        gaps: Vec<Interval>,
        resolver: &RecoveryResolver,
    ) -> std::result::Result<(), TranscriptionError> {
        let _guard = self.serial.lock().await;
        let generation = self.generation.load(Ordering::Acquire);
        self.check(generation)?;
        let snapshot = store.snapshot(transcript.clone())?.receive().await?;
        let offset =
            chunk.capture_started_at as i64 - snapshot.started_at + chunk.audio_start_ms as i64;
        let before = snapshot.words;
        let path = PathBuf::from(&chunk.path);
        let batch = self.cancellation.child_token();
        let _stop_batch = batch.clone().drop_guard();
        let transcribe = async {
            let params = resolver(session.clone(), path.clone()).await?;
            if params.session_id != session.0.as_ref()
                || std::path::Path::new(&params.file_path) != path
            {
                return Err(ServiceError::Conflict.into());
            }
            Ok::<_, TranscriptionError>(run_batch(Arc::new(BatchAdapter(batch)), params).await?)
        };
        let output = tokio::select! {
            _ = self.cancellation.cancelled() => return Err(ServiceError::Cancelled.into()),
            result = tokio::time::timeout(self.timeout, transcribe) => result.map_err(|_| TranscriptionError {
                error: failure(REPAIR_TIMED_OUT),
                kind: Some(BatchFailureKind::Timeout),
            })??,
        };
        self.check(generation)?;
        let coverage = output.coverage;
        let mut words = Vec::new();
        let mut hints = Vec::new();
        let mut text_bytes = 0;
        let mut spoken = false;
        for channel in output.response.results.channels {
            let Some(alternative) = channel.alternatives.into_iter().next() else {
                continue;
            };
            spoken |= !alternative.transcript.trim().is_empty();
            for word in alternative.words {
                if !word.start.is_finite()
                    || !word.end.is_finite()
                    || word.start < 0.
                    || word.end < word.start
                {
                    return Err(failure("Provider returned invalid recovery timestamps.").into());
                }
                let text = format!("{} ", word.punctuated_word.unwrap_or(word.word));
                text_bytes += text.len();
                if words.len() >= MAX_WORDS || text_bytes > MAX_TEXT {
                    return Err(failure(
                        "Recovery transcript exceeds safe bounds; chunk retained.",
                    )
                    .into());
                }
                let id = uuid::Uuid::new_v4().to_string();
                if let Some(speaker) = word.speaker {
                    hints.push(json!({
                        "id": format!("{id}:provider_speaker_index"), "word_id": id,
                        "type": "provider_speaker_index",
                        "value": json!({"channel": word.channel, "speaker_index": speaker}).to_string(),
                    }));
                }
                words.push(Word {
                    id,
                    text,
                    start_ms: (word.start * 1000.) as i64 + offset,
                    end_ms: (word.end * 1000.) as i64 + offset,
                    channel: word.channel,
                    extra: BTreeMap::new(),
                });
            }
        }
        // Text without word timings can't be placed in the transcript, so the chunk stays for a
        // retry rather than being released as silence.
        if words.is_empty() && spoken {
            return Err(
                failure("Recovery provider returned no words; chunk retained for retry.").into(),
            );
        }
        // A chunk without speech has nothing to repair and is released, as 1.x did.
        if !words.is_empty() {
            self.check(generation)?;
            store
                .repair(transcript, before, words, hints, gaps)?
                .receive()
                .await?;
        }
        self.check(generation)?;
        let directory = path
            .parent()
            .and_then(|path| path.parent())
            .ok_or_else(|| failure("Invalid recovery chunk path."))?;
        release(directory, chunk.id).await?;
        // Counted once the chunk is released, so a retried chunk isn't counted twice.
        if let Some(coverage) = coverage {
            self.coverage
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .merge(coverage);
        }
        Ok(())
    }

    fn check(&self, generation: u64) -> Result<()> {
        if self.cancellation.is_cancelled() || self.generation.load(Ordering::Acquire) != generation
        {
            Err(ServiceError::Cancelled)
        } else {
            Ok(())
        }
    }
}
