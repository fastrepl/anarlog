use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::SqlitePool;
use tauri::Manager;
use tauri_plugin_fs_sync::FsSyncPluginExt;
use tauri_specta::Event;

use crate::{BatchSessionRegistry, ListenerPluginExt};

const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const VOICEPRINT_CLEANUP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

const AUDIO_RETENTION_SETTING_ID: &str = "audio_retention";
const SAVE_RECORDINGS_SETTING_ID: &str = "save_recordings";
const LEGACY_SETTINGS_ID: &str = "legacy_settings_document";
const LEGACY_MAIN_VALUES_ID: &str = "legacy_main_values_document";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioRetentionPolicy {
    None,
    OneDay,
    ThreeDays,
    OneWeek,
    OneMonth,
    Forever,
}

impl AudioRetentionPolicy {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(false) => Some(Self::None),
            Value::Bool(true) => Some(Self::Forever),
            Value::String(value) => match value.as_str() {
                "none" => Some(Self::None),
                "oneDay" => Some(Self::OneDay),
                "threeDays" => Some(Self::ThreeDays),
                "oneWeek" => Some(Self::OneWeek),
                "oneMonth" => Some(Self::OneMonth),
                "forever" => Some(Self::Forever),
                _ => None,
            },
            _ => None,
        }
    }

    fn duration_ms(self) -> Option<i64> {
        match self {
            Self::None => Some(0),
            Self::OneDay => Some(DAY_MS),
            Self::ThreeDays => Some(3 * DAY_MS),
            Self::OneWeek => Some(7 * DAY_MS),
            Self::OneMonth => Some(30 * DAY_MS),
            Self::Forever => None,
        }
    }
}

#[derive(Debug, Default)]
struct StoredRetentionSettings {
    audio_retention: Option<String>,
    save_recordings: Option<String>,
    legacy_settings: Option<String>,
    legacy_main_values: Option<String>,
}

/// Mirrors the desktop settings resolution: direct row, then legacy documents,
/// then `save_recordings = false`, then the `forever` default.
fn resolve_policy(stored: &StoredRetentionSettings) -> AudioRetentionPolicy {
    let parse = |json: &Option<String>| {
        json.as_deref()
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
    };

    if let Some(policy) = parse(&stored.audio_retention)
        .as_ref()
        .and_then(AudioRetentionPolicy::from_value)
    {
        return policy;
    }

    let legacy_settings = parse(&stored.legacy_settings).unwrap_or(Value::Null);
    let legacy_main_values = parse(&stored.legacy_main_values).unwrap_or(Value::Null);
    let legacy = [
        legacy_settings.pointer("/general/audio_retention"),
        legacy_settings.pointer("/general/saveAudioAfterMeeting"),
        legacy_settings.pointer("/general/save_recordings"),
        legacy_main_values.get("audio_retention"),
        legacy_main_values.get("save_recordings"),
    ];
    if let Some(policy) = legacy
        .into_iter()
        .flatten()
        .find_map(AudioRetentionPolicy::from_value)
    {
        return policy;
    }

    if parse(&stored.save_recordings) == Some(Value::Bool(false)) {
        return AudioRetentionPolicy::None;
    }
    AudioRetentionPolicy::Forever
}

async fn load_policy(pool: &SqlitePool) -> Result<AudioRetentionPolicy, sqlx::Error> {
    let get = |id| anlg_db_app::get_app_setting_json(pool, id);
    Ok(resolve_policy(&StoredRetentionSettings {
        audio_retention: get(AUDIO_RETENTION_SETTING_ID).await?,
        save_recordings: get(SAVE_RECORDINGS_SETTING_ID).await?,
        legacy_settings: get(LEGACY_SETTINGS_ID).await?,
        legacy_main_values: get(LEGACY_MAIN_VALUES_ID).await?,
    }))
}

fn is_expired(created_at_ms: Option<i64>, policy: AudioRetentionPolicy, now_ms: i64) -> bool {
    match (policy, policy.duration_ms(), created_at_ms) {
        (AudioRetentionPolicy::None, _, _) => true,
        (_, Some(duration), Some(created_at)) => now_ms >= created_at.saturating_add(duration),
        _ => false,
    }
}

fn retention_expired(
    candidate: &anlg_db_app::SessionAudioRetentionCandidate,
    policy: AudioRetentionPolicy,
    now_ms: i64,
) -> bool {
    if policy == AudioRetentionPolicy::None && !candidate.has_words {
        return false;
    }
    is_expired(candidate.created_at_ms, policy, now_ms)
}

async fn session_audio_is_expired(pool: &SqlitePool, session_id: &str) -> Result<bool, String> {
    let policy = load_policy(pool).await.map_err(|e| e.to_string())?;
    let candidate = anlg_db_app::get_session_audio_retention_candidate(pool, session_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(candidate.is_some_and(|candidate| {
        retention_expired(&candidate, policy, chrono::Utc::now().timestamp_millis())
    }))
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum SessionAudioRetentionPhase {
    Deleting,
    Deleted,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, specta::Type, tauri_specta::Event)]
pub struct SessionAudioRetentionEvent {
    pub session_id: String,
    pub phase: SessionAudioRetentionPhase,
}

fn db_pool<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<SqlitePool> {
    app.try_state::<tauri_plugin_db::ManagedState>()
        .map(|state| state.pool().clone())
}

fn batch_session_belongs_to(batch_session_id: &str, session_id: &str) -> bool {
    batch_session_id
        .strip_prefix(session_id)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// Conservative: any uncertainty about capture or batch state keeps the audio.
async fn session_audio_is_idle<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    session_id: &str,
) -> bool {
    let Ok(snapshot) = app.listener().get_capture_snapshot().await else {
        return false;
    };
    if snapshot.active_session_id.as_deref() == Some(session_id)
        || snapshot
            .finalizing_session_ids
            .iter()
            .any(|id| id == session_id)
    {
        return false;
    }

    let registry = app.state::<Arc<BatchSessionRegistry>>();
    registry.sessions.lock().is_ok_and(|sessions| {
        !sessions
            .keys()
            .any(|id| batch_session_belongs_to(id, session_id))
    })
}

#[derive(Clone, Copy)]
enum Eligibility {
    Expired,
    Processed,
    LogicallyDeleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlinkScope<'a> {
    /// Session-wide deletion (tombstoned recording): remove every recording format and artifact.
    All,
    /// Version-specific local eviction: remove only artifacts belonging to the targeted SHA-256.
    Version(Option<&'a str>),
}

async fn evict_session_audio_with_unlinker(
    pool: &SqlitePool,
    session_id: &str,
    eligibility: Eligibility,
    disk_state: tauri_plugin_fs_sync::SessionAudioDiskState,
    mut emit: impl FnMut(SessionAudioRetentionPhase),
    unlink: impl FnOnce(UnlinkScope<'_>) -> Result<bool, String>,
) -> Result<bool, String> {
    let eligible = match eligibility {
        Eligibility::Expired => session_audio_is_expired(pool, session_id).await?,
        Eligibility::Processed => anlg_db_app::session_audio_is_processed(pool, session_id)
            .await
            .map_err(|e| e.to_string())?,
        Eligibility::LogicallyDeleted => {
            anlg_db_app::session_audio_is_logically_deleted(pool, session_id)
                .await
                .map_err(|e| e.to_string())?
        }
    };
    if !eligible {
        return Ok(false);
    }

    let db_state = anlg_db_app::get_session_audio_eviction_state(pool, session_id)
        .await
        .map_err(|e| e.to_string())?;
    let is_tombstone = db_state.as_ref().is_some_and(|state| state.deleted);
    let target_sha256 = if is_tombstone {
        if disk_state.has_artifacts || matches!(eligibility, Eligibility::LogicallyDeleted) {
            db_state.as_ref().map(|state| state.catalog_sha256.clone())
        } else {
            None
        }
    } else if matches!(eligibility, Eligibility::LogicallyDeleted)
        && let Some(ref state) = db_state
        && state.pending_unlink
    {
        Some(state.absent_sha256.clone())
    } else if !disk_state.primary_sha256s.is_empty() {
        if let Some(ref state) = db_state
            && !state.catalog_sha256.is_empty()
            && disk_state
                .primary_sha256s
                .iter()
                .any(|sha| sha == &state.catalog_sha256)
        {
            Some(state.catalog_sha256.clone())
        } else {
            Some(disk_state.primary_sha256s[0].clone())
        }
    } else if let Some(state) = db_state {
        if state.pending_unlink {
            Some(state.absent_sha256)
        } else if state.local_present {
            Some(state.catalog_sha256)
        } else {
            None
        }
    } else {
        None
    };

    if !disk_state.has_artifacts && target_sha256.is_none() {
        return Ok(false);
    }

    emit(SessionAudioRetentionPhase::Deleting);
    // Invalidate in-flight restores and record pending unlink for the exact evicted version
    // before unlinking on disk so a concurrent restore commit cannot publish the recording back
    // while failed or interrupted unlinks stay retryable on subsequent sweeps.
    if let Some(ref target_sha) = target_sha256 {
        anlg_db_app::begin_session_audio_unlink(pool, session_id, target_sha)
            .await
            .map_err(|e| e.to_string())?;
    }
    let unlink_scope = if is_tombstone {
        UnlinkScope::All
    } else {
        UnlinkScope::Version(target_sha256.as_deref())
    };
    let deleted = unlink(unlink_scope)?;
    if let Some(ref target_sha) = target_sha256 {
        anlg_db_app::finish_session_audio_unlink(pool, session_id, target_sha)
            .await
            .map_err(|e| e.to_string())?;
    }
    if deleted {
        emit(SessionAudioRetentionPhase::Deleted);
    }
    Ok(deleted)
}

async fn delete_local_audio<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pool: &SqlitePool,
    session_id: &str,
    eligibility: Eligibility,
) -> Result<bool, String> {
    let _guard = app.fs_sync().lock_session_audio(session_id).await;
    if !session_audio_is_idle(app, session_id).await {
        return Ok(false);
    }
    let disk_state = app.fs_sync().inspect_session_audio_locked(session_id)?;
    evict_session_audio_with_unlinker(
        pool,
        session_id,
        eligibility,
        disk_state,
        |phase| {
            let _ = SessionAudioRetentionEvent {
                session_id: session_id.to_string(),
                phase,
            }
            .emit(app);
        },
        |scope| match scope {
            UnlinkScope::All => app.fs_sync().delete_session_audio_locked(session_id),
            UnlinkScope::Version(expected_sha256) => app
                .fs_sync()
                .delete_session_audio_version_locked(session_id, expected_sha256),
        },
    )
    .await
}

async fn sweep<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pool: &SqlitePool,
) -> Result<(), String> {
    let logically_deleted = anlg_db_app::list_logically_deleted_session_audio(pool)
        .await
        .map_err(|e| e.to_string())?;
    for session_id in logically_deleted {
        if let Err(error) =
            delete_local_audio(app, pool, &session_id, Eligibility::LogicallyDeleted).await
        {
            tracing::warn!(%session_id, %error, "deleted_session_audio_cleanup_failed");
        }
    }

    let policy = load_policy(pool).await.map_err(|e| e.to_string())?;
    if policy == AudioRetentionPolicy::Forever {
        return Ok(());
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let candidates = anlg_db_app::list_session_audio_retention_candidates(pool)
        .await
        .map_err(|e| e.to_string())?;
    for candidate in candidates {
        if !retention_expired(&candidate, policy, now_ms) {
            continue;
        }
        let session_id = candidate.session_id;
        if let Err(error) = delete_local_audio(app, pool, &session_id, Eligibility::Expired).await {
            tracing::warn!(%session_id, %error, "expired_session_audio_cleanup_failed");
        }
    }
    Ok(())
}

pub(crate) fn spawn<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_voiceprint_cleanup: Option<Instant> = None;
        loop {
            interval.tick().await;
            let Some(pool) = db_pool(&app) else {
                continue;
            };
            if let Err(error) = sweep(&app, &pool).await {
                tracing::warn!(%error, "audio_retention_sweep_failed");
            }
            if last_voiceprint_cleanup.is_none_or(|at| at.elapsed() >= VOICEPRINT_CLEANUP_INTERVAL)
            {
                last_voiceprint_cleanup = Some(Instant::now());
                if let Err(error) =
                    crate::voiceprint::cleanup_expired_voiceprint_candidates(&app, &pool).await
                {
                    tracing::warn!(%error, "voiceprint_candidate_cleanup_failed");
                }
            }
        }
    });
}

/// Deletes local audio right after processing when the retention policy is `none`.
#[tauri::command]
#[specta::specta]
pub async fn delete_processed_session_audio<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    session_id: String,
) -> Result<bool, String> {
    let pool = db_pool(&app).ok_or_else(|| "database is not ready yet".to_string())?;
    if load_policy(&pool).await.map_err(|e| e.to_string())? != AudioRetentionPolicy::None {
        return Ok(false);
    }
    delete_local_audio(&app, &pool, &session_id, Eligibility::Processed).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(
        audio_retention: Option<&str>,
        save_recordings: Option<&str>,
        legacy_settings: Option<&str>,
        legacy_main_values: Option<&str>,
    ) -> StoredRetentionSettings {
        StoredRetentionSettings {
            audio_retention: audio_retention.map(str::to_string),
            save_recordings: save_recordings.map(str::to_string),
            legacy_settings: legacy_settings.map(str::to_string),
            legacy_main_values: legacy_main_values.map(str::to_string),
        }
    }

    #[test]
    fn retention_policy_never_deletes_audio_the_user_chose_to_keep() {
        use AudioRetentionPolicy as P;
        let cases = [
            (stored(None, None, None, None), P::Forever),
            (stored(Some(r#""unknown""#), None, None, None), P::Forever),
            (stored(Some("not json"), Some("false"), None, None), P::None),
            (
                stored(Some(r#""oneWeek""#), Some("false"), None, None),
                P::OneWeek,
            ),
            (stored(Some("true"), Some("false"), None, None), P::Forever),
            (stored(Some("false"), None, None, None), P::None),
            (
                stored(
                    None,
                    Some("false"),
                    Some(r#"{"general":{"saveAudioAfterMeeting":"threeDays"}}"#),
                    None,
                ),
                P::ThreeDays,
            ),
            (
                stored(None, None, None, Some(r#"{"save_recordings":false}"#)),
                P::None,
            ),
        ];
        for (settings, expected) in cases {
            assert_eq!(resolve_policy(&settings), expected, "{settings:?}");
        }
    }

    #[test]
    fn retention_window_starts_at_session_creation() {
        let created = Some(1_000);
        assert!(!is_expired(
            created,
            AudioRetentionPolicy::OneDay,
            1_000 + DAY_MS - 1
        ));
        assert!(is_expired(
            created,
            AudioRetentionPolicy::OneDay,
            1_000 + DAY_MS
        ));
        assert!(!is_expired(None, AudioRetentionPolicy::OneMonth, i64::MAX));
        assert!(!is_expired(
            created,
            AudioRetentionPolicy::Forever,
            i64::MAX
        ));
        assert!(is_expired(None, AudioRetentionPolicy::None, 0));
    }

    #[test]
    fn batch_sessions_match_their_capture_session_only() {
        assert!(batch_session_belongs_to("s1", "s1"));
        assert!(batch_session_belongs_to("s1:recovery", "s1"));
        assert!(!batch_session_belongs_to("s10", "s1"));
    }

    #[tokio::test]
    async fn failed_unlink_stays_retryable_while_blocking_inflight_restore_and_empty_sweep_preserves_newer_version()
     {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let pool = db.pool();
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, created_at)
             VALUES ('s-tomb', 'ws1', '2020-01-01T00:00:00.000Z'),
                    ('s-exp', 'ws1', '2020-01-01T00:00:00.000Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES ('audio_retention', '\"oneDay\"')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id, deleted_at
             ) VALUES
               ('session-audio:s-tomb', 'ws1', 's-tomb', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                128, ?, 'private_cloud', 'ws1/a.anb1', 1, 'session_audio', 'primary',
                '2026-07-18T00:00:00.000Z'),
               ('session-audio:s-exp', 'ws1', 's-exp', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                128, ?, 'private_cloud', 'ws1/b.anb1', 1, 'session_audio', 'primary', NULL)",
        )
        .bind(&sha_a)
        .bind(&sha_b)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink
             ) VALUES
               ('session-audio:s-tomb', 's-tomb', 'audio.mp3', 'present', '', 0),
               ('session-audio:s-exp', 's-exp', 'audio.mp3', 'absent', ?, 0)",
        )
        .bind(&sha_a)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_transfer_jobs (
               id, attachment_id, session_id, workspace_id, direction,
               expected_sha256, expected_size_bytes, object_key, phase, attempt_count
             ) VALUES
               ('dl-tomb-a', 'session-audio:s-tomb', 's-tomb', 'ws1', 'download', ?, 128, 'ws1/a.anb1', 'transferring', 1),
               ('dl-exp-b', 'session-audio:s-exp', 's-exp', 'ws1', 'download', ?, 128, 'ws1/b.anb1', 'queued', 0)",
        )
        .bind(&sha_a)
        .bind(&sha_b)
        .execute(pool)
        .await
        .unwrap();

        // 1. Failed unlink invalidates in-flight restore for A and keeps s-tomb retryable.
        let disk_a = tauri_plugin_fs_sync::SessionAudioDiskState {
            primary_sha256s: vec![sha_a.clone()],
            has_artifacts: true,
        };
        let err = evict_session_audio_with_unlinker(
            pool,
            "s-tomb",
            Eligibility::LogicallyDeleted,
            disk_a.clone(),
            |_| {},
            |_| Err("transient unlink error".to_string()),
        )
        .await
        .unwrap_err();
        assert!(err.contains("transient unlink error"));
        let (phase_a, attempt_a): (String, i64) = sqlx::query_as(
            "SELECT phase, attempt_count FROM attachment_transfer_jobs WHERE id = 'dl-tomb-a'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(phase_a, "completed");
        assert_eq!(attempt_a, 2);
        assert_eq!(
            anlg_db_app::list_logically_deleted_session_audio(pool)
                .await
                .unwrap(),
            vec!["s-tomb".to_string()]
        );

        // Retry sweep succeeds with session-wide deletion and clears pending_unlink.
        assert!(
            evict_session_audio_with_unlinker(
                pool,
                "s-tomb",
                Eligibility::LogicallyDeleted,
                disk_a,
                |_| {},
                |scope| {
                    assert_eq!(scope, UnlinkScope::All);
                    Ok(true)
                },
            )
            .await
            .unwrap()
        );
        assert!(
            anlg_db_app::list_logically_deleted_session_audio(pool)
                .await
                .unwrap()
                .is_empty()
        );

        // 2. Empty expired sweep on s-exp (A already evicted, B synced with no file on disk)
        // must NOT overwrite A's absent_sha256 with B's hash or cancel B's download.
        let empty_disk = tauri_plugin_fs_sync::SessionAudioDiskState {
            primary_sha256s: Vec::new(),
            has_artifacts: false,
        };
        assert!(
            !evict_session_audio_with_unlinker(
                pool,
                "s-exp",
                Eligibility::Expired,
                empty_disk,
                |_| {},
                |_| Ok(false),
            )
            .await
            .unwrap()
        );
        let absent_sha: String = sqlx::query_scalar(
            "SELECT absent_sha256 FROM attachment_local_state
             WHERE attachment_id = 'session-audio:s-exp'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(absent_sha, sha_a);
        let phase_b: String =
            sqlx::query_scalar("SELECT phase FROM attachment_transfer_jobs WHERE id = 'dl-exp-b'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(phase_b, "queued");
    }

    #[tokio::test]
    async fn eviction_preserves_different_format_replacement_restored_before_unlink() {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let pool = db.pool();
        let dir =
            std::env::temp_dir().join(format!("audio-retention-race-{}", uuid::Uuid::new_v4()));
        let tmp_dir =
            std::env::temp_dir().join(format!("audio-retention-wav-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let old_mp3 = dir.join("audio.mp3");
        let new_wav = dir.join("audio.wav");
        std::fs::write(&old_mp3, b"ID3-old-mp3").unwrap();
        let sha_a = tauri_plugin_fs_sync::audio::metadata(&dir)
            .unwrap()
            .unwrap()
            .sha256;
        let wav_bytes = b"RIFF-replacement-wav";
        std::fs::write(tmp_dir.join("audio.wav"), wav_bytes).unwrap();
        let sha_b = tauri_plugin_fs_sync::audio::metadata(&tmp_dir)
            .unwrap()
            .unwrap()
            .sha256;

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, created_at)
             VALUES ('s-race', 'ws1', '2020-01-01T00:00:00.000Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_settings (id, value_json) VALUES ('audio_retention', '\"oneDay\"')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id, deleted_at
             ) VALUES (
               'session-audio:s-race', 'ws1', 's-race', 'audio.wav', 'audio.wav', 'audio/wav',
               ?, ?, 'private_cloud', 'ws1/b.anb1', 1, 'session_audio', 'primary', NULL
             )",
        )
        .bind(wav_bytes.len() as i64)
        .bind(&sha_b)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink
             ) VALUES ('session-audio:s-race', 's-race', 'audio.mp3', 'present', '', 0)",
        )
        .execute(pool)
        .await
        .unwrap();

        let disk_a = tauri_plugin_fs_sync::SessionAudioDiskState {
            primary_sha256s: vec![sha_a.clone()],
            has_artifacts: true,
        };
        let session_dir = dir.clone();
        let deleted = evict_session_audio_with_unlinker(
            pool,
            "s-race",
            Eligibility::Expired,
            disk_a,
            |_| {},
            |scope| {
                assert_eq!(scope, UnlinkScope::Version(Some(sha_a.as_str())));
                let UnlinkScope::Version(expected_sha256) = scope else {
                    unreachable!();
                };
                // Replacement audio.wav arrives on disk before the targeted unlink runs.
                std::fs::write(session_dir.join("audio.wav"), wav_bytes)
                    .map_err(|e| e.to_string())?;
                tauri_plugin_fs_sync::audio::delete_version(&session_dir, expected_sha256)
                    .map_err(|e| e.to_string())
            },
        )
        .await
        .unwrap();
        assert!(deleted);
        assert!(!old_mp3.exists());
        assert_eq!(std::fs::read(&new_wav).unwrap(), wav_bytes);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn tombstone_cleanup_removes_all_audio_formats_while_pending_unlink_retry_targets_evicted_version()
     {
        let db = anlg_db_core::Db::connect_memory_plain().await.unwrap();
        anlg_db_app::prepare_schema(&db).await.unwrap();
        let pool = db.pool();
        let tomb_dir =
            std::env::temp_dir().join(format!("audio-retention-tomb-{}", uuid::Uuid::new_v4()));
        let retry_dir =
            std::env::temp_dir().join(format!("audio-retention-retry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tomb_dir).unwrap();
        std::fs::create_dir_all(&retry_dir).unwrap();

        let tomb_wav = tomb_dir.join("audio.wav");
        let tomb_mp3 = tomb_dir.join("audio.mp3");
        let tomb_mic = tomb_dir.join("audio_mic.wav");
        std::fs::write(&tomb_wav, b"RIFF-older-wav").unwrap();
        std::fs::write(&tomb_mp3, b"ID3-imported-mp3").unwrap();
        std::fs::write(&tomb_mic, b"RIFF-aux-mic").unwrap();
        let tomb_files = tauri_plugin_fs_sync::audio::primary_files_metadata(&tomb_dir).unwrap();
        assert_eq!(tomb_files.len(), 2);
        let tomb_mp3_sha = tomb_files
            .iter()
            .find(|meta| meta.filename == "audio.mp3")
            .unwrap()
            .sha256
            .clone();

        let retry_mp3 = retry_dir.join("audio.mp3");
        let retry_wav = retry_dir.join("audio.wav");
        std::fs::write(&retry_mp3, b"ID3-evicted-mp3").unwrap();
        std::fs::write(&retry_wav, b"RIFF-restored-wav").unwrap();
        let retry_files = tauri_plugin_fs_sync::audio::primary_files_metadata(&retry_dir).unwrap();
        let retry_mp3_sha = retry_files
            .iter()
            .find(|meta| meta.filename == "audio.mp3")
            .unwrap()
            .sha256
            .clone();
        let retry_wav_sha = retry_files
            .iter()
            .find(|meta| meta.filename == "audio.wav")
            .unwrap()
            .sha256
            .clone();

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, created_at)
             VALUES ('s-tomb-multi', 'ws1', '2026-01-01T00:00:00.000Z'),
                    ('s-retry-live', 'ws1', '2026-01-01T00:00:00.000Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, filename, relative_path, content_type,
               size_bytes, sha256, storage_kind, cloud_object_key, cloud_sync_enabled,
               source_type, source_id, deleted_at
             ) VALUES
               ('session-audio:s-tomb-multi', 'ws1', 's-tomb-multi', 'audio.mp3', 'audio.mp3', 'audio/mpeg',
                16, ?, 'private_cloud', 'ws1/tomb.anb1', 1, 'session_audio', 'primary',
                '2026-07-18T00:00:00.000Z'),
               ('session-audio:s-retry-live', 'ws1', 's-retry-live', 'audio.wav', 'audio.wav', 'audio/wav',
                17, ?, 'private_cloud', 'ws1/retry.anb1', 1, 'session_audio', 'primary', NULL)",
        )
        .bind(&tomb_mp3_sha)
        .bind(&retry_wav_sha)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attachment_local_state (
               attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink
             ) VALUES
               ('session-audio:s-tomb-multi', 's-tomb-multi', 'audio.mp3', 'present', '', 0),
               ('session-audio:s-retry-live', 's-retry-live', 'audio.mp3', 'absent', ?, 1)",
        )
        .bind(&retry_mp3_sha)
        .execute(pool)
        .await
        .unwrap();

        // 1. Tombstone cleanup uses session-wide deletion and removes both audio.mp3 and audio.wav.
        let tomb_disk = tauri_plugin_fs_sync::SessionAudioDiskState {
            primary_sha256s: tomb_files.into_iter().map(|meta| meta.sha256).collect(),
            has_artifacts: true,
        };
        let tomb_dir_for_unlink = tomb_dir.clone();
        let tomb_deleted = evict_session_audio_with_unlinker(
            pool,
            "s-tomb-multi",
            Eligibility::LogicallyDeleted,
            tomb_disk,
            |_| {},
            |scope| {
                assert_eq!(scope, UnlinkScope::All);
                tauri_plugin_fs_sync::audio::delete_all(&tomb_dir_for_unlink)
                    .map_err(|e| e.to_string())
            },
        )
        .await
        .unwrap();
        assert!(tomb_deleted);
        assert!(!tomb_mp3.exists());
        assert!(!tomb_wav.exists());
        assert!(!tomb_mic.exists());
        assert!(
            !anlg_db_app::session_audio_is_logically_deleted(pool, "s-tomb-multi")
                .await
                .unwrap()
        );

        // 2. Non-tombstone pending_unlink retry stays hash-targeted and preserves audio.wav.
        let retry_disk = tauri_plugin_fs_sync::SessionAudioDiskState {
            primary_sha256s: retry_files.into_iter().map(|meta| meta.sha256).collect(),
            has_artifacts: true,
        };
        let retry_dir_for_unlink = retry_dir.clone();
        let retry_deleted = evict_session_audio_with_unlinker(
            pool,
            "s-retry-live",
            Eligibility::LogicallyDeleted,
            retry_disk,
            |_| {},
            |scope| {
                assert_eq!(scope, UnlinkScope::Version(Some(retry_mp3_sha.as_str())));
                let UnlinkScope::Version(expected) = scope else {
                    unreachable!();
                };
                tauri_plugin_fs_sync::audio::delete_version(&retry_dir_for_unlink, expected)
                    .map_err(|e| e.to_string())
            },
        )
        .await
        .unwrap();
        assert!(retry_deleted);
        assert!(!retry_mp3.exists());
        assert_eq!(std::fs::read(&retry_wav).unwrap(), b"RIFF-restored-wav");
        assert!(
            !anlg_db_app::session_audio_is_logically_deleted(pool, "s-retry-live")
                .await
                .unwrap()
        );

        let _ = std::fs::remove_dir_all(&tomb_dir);
        let _ = std::fs::remove_dir_all(&retry_dir);
    }
}
