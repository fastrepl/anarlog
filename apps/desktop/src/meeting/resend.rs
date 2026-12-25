use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

use anlg_listener2_core::BatchProvider;
use desktop_runtime::{Reply, Result, RuntimeHandle, SessionId};
use serde_json::json;

use super::{model::failure, store::statement};

pub(crate) const SAVED_AUDIO: &str = "saved";
pub(super) const LIVE_AUDIO: &str = "live";
const CLEAR: &str = "DELETE FROM app_settings WHERE id = ?";

#[derive(Default)]
struct Unstored {
    audio: BTreeSet<String>,
    held: bool,
}

static UNSTORED: Mutex<BTreeMap<String, Unstored>> = Mutex::new(BTreeMap::new());

fn unstored_audio() -> MutexGuard<'static, BTreeMap<String, Unstored>> {
    UNSTORED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn setting(session: &str) -> String {
    format!("capture_retry:{session}")
}

pub(super) fn on_device(provider: &BatchProvider) -> bool {
    matches!(
        provider,
        BatchProvider::WhisperLocal
            | BatchProvider::Soniqo
            | BatchProvider::AppleSpeech
            | BatchProvider::Am
    )
}

pub(crate) fn sent(session: &SessionId, audio: &str) -> bool {
    unstored_audio()
        .entry(session.0.to_string())
        .or_default()
        .audio
        .insert(audio.to_owned())
}

pub(crate) fn unstored(session: &SessionId, audio: &str) -> bool {
    unstored_audio()
        .get(session.0.as_ref())
        .is_some_and(|unstored| unstored.audio.contains(audio))
}

pub(crate) fn settle(runtime: &RuntimeHandle, session: &SessionId, audio: &str) {
    settle_where(runtime, session, |settled| settled == audio);
}

pub(super) fn settle_capture(runtime: &RuntimeHandle, session: &SessionId) {
    settle_where(runtime, session, |settled| settled != SAVED_AUDIO);
}

fn settle_where(runtime: &RuntimeHandle, session: &SessionId, settled: impl Fn(&str) -> bool) {
    let mut sessions = unstored_audio();
    let Some(unstored) = sessions.get_mut(session.0.as_ref()) else {
        return;
    };
    unstored.audio.retain(|audio| !settled(audio));
    if !unstored.audio.is_empty() {
        return;
    }
    let held = unstored.held;
    sessions.remove(session.0.as_ref());
    if held {
        write(runtime, CLEAR, vec![json!(setting(&session.0))]);
    }
}

pub(crate) fn hold(runtime: &RuntimeHandle, session: &SessionId) {
    let mut sessions = unstored_audio();
    let Some(unstored) = sessions.get_mut(session.0.as_ref()) else {
        return;
    };
    unstored.held = true;
    write(
        runtime,
        "INSERT INTO app_settings (id, value_json) VALUES (?, 'true') ON CONFLICT(id) DO NOTHING",
        vec![json!(setting(&session.0))],
    );
}

pub(super) fn stopped(session: &SessionId) {
    let mut sessions = unstored_audio();
    if let Some(unstored) = sessions.get_mut(session.0.as_ref()) {
        unstored.audio.remove(SAVED_AUDIO);
        if unstored.audio.is_empty() && !unstored.held {
            sessions.remove(session.0.as_ref());
        }
    }
}

pub(crate) fn forget(session: &SessionId) {
    unstored_audio().remove(session.0.as_ref());
}

fn write(runtime: &RuntimeHandle, sql: &'static str, params: Vec<serde_json::Value>) {
    crate::log_err!(runtime.submit(move |services| async move {
        crate::log_err!(
            services
                .executor
                .execute_transaction(vec![statement(sql, params, None)])
                .await
        );
        Ok(())
    }));
}

pub(crate) async fn waiting(runtime: &RuntimeHandle, session: &SessionId) -> Result<bool> {
    if unstored_audio()
        .get(session.0.as_ref())
        .is_some_and(|unstored| unstored.held)
    {
        return Ok(true);
    }
    let id = setting(&session.0);
    runtime
        .submit(move |services| async move {
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_settings WHERE id = ?)")
                .bind(id)
                .fetch_one(services.db.pool())
                .await
                .map_err(failure)
        })?
        .receive()
        .await
}

pub(super) async fn clear_saved_audio(
    transaction: &mut sqlx::SqliteConnection,
    session: &str,
) -> Result<()> {
    sqlx::query("DELETE FROM app_settings WHERE id = ? AND NOT EXISTS (SELECT 1 FROM app_settings WHERE id = ?)")
        .bind(setting(session))
        .bind(format!("capture_lifecycle_pending:{session}"))
        .execute(transaction)
        .await
        .map(|_| ())
        .map_err(failure)
}

pub(super) enum Retry {
    Capture,
    SavedAudio,
}

pub(super) fn release(
    runtime: &RuntimeHandle,
    session: &SessionId,
) -> Result<Reply<Option<Retry>>> {
    let mut sessions = unstored_audio();
    let held = sessions
        .get(session.0.as_ref())
        .is_some_and(|unstored| unstored.held);
    let id = session.0.clone();
    let reply = runtime.submit(move |services| async move {
        let pool = services.db.pool();
        let cleared = sqlx::query(CLEAR)
            .bind(setting(&id))
            .execute(pool)
            .await
            .map_err(failure)?
            .rows_affected();
        if cleared == 0 && !held {
            return Ok(None);
        }
        let captures = sqlx::query("UPDATE app_settings SET value_json = CASE WHEN json_valid(value_json) THEN json_remove(value_json, '$.repairFailure') ELSE value_json END WHERE id = ?")
            .bind(format!("capture_lifecycle_pending:{id}"))
            .execute(pool)
            .await
            .map_err(failure)?
            .rows_affected();
        Ok(Some(if captures > 0 {
            Retry::Capture
        } else {
            Retry::SavedAudio
        }))
    })?;
    sessions.remove(session.0.as_ref());
    Ok(reply)
}
