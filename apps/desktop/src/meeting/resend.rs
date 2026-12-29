use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

use anlg_db_execute::TransactionStatement;
use anlg_listener2_core::BatchProvider;
use desktop_runtime::{Reply, Result, RuntimeHandle, SessionId};
use serde_json::json;

use super::{model::failure, store::statement};

pub(crate) const SAVED_AUDIO: &str = "saved";
pub(super) const UNFINISHED: &str = "unfinished";
const REMOVE: &str = "UPDATE app_settings SET value_json = (SELECT json_group_array(value) FROM json_each(app_settings.value_json) WHERE value NOT IN (SELECT value FROM json_each(?2))) WHERE id = ?1";
const KEEP_SAVED: &str = "UPDATE app_settings SET value_json = (SELECT json_group_array(value) FROM json_each(app_settings.value_json) WHERE value = ?2) WHERE id = ?1";
const DROP_EMPTY: &str =
    "DELETE FROM app_settings WHERE id = ? AND json_array_length(value_json) = 0";
const DROP_ANSWERED: &str = "DELETE FROM app_settings WHERE id = ? AND (json_array_length(value_json) = 0 OR NOT EXISTS (SELECT 1 FROM app_settings WHERE id = ?))";

#[derive(Default)]
struct Unstored {
    audio: BTreeSet<String>,
    held: BTreeSet<String>,
    retrying: BTreeSet<String>,
}

impl Unstored {
    fn is_empty(&self) -> bool {
        self.audio.is_empty() && self.retrying.is_empty()
    }
}

static UNSTORED: Mutex<BTreeMap<String, Unstored>> = Mutex::new(BTreeMap::new());

fn unstored_audio() -> MutexGuard<'static, BTreeMap<String, Unstored>> {
    UNSTORED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn setting(session: &str) -> String {
    format!("capture_retry:{session}")
}

pub(super) fn live(capture_id: &str) -> String {
    format!("live:{capture_id}")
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
    let mut sessions = unstored_audio();
    let unstored = sessions.entry(session.0.to_string()).or_default();
    unstored.audio.insert(audio.to_owned()) && !unstored.retrying.contains(audio)
}

pub(crate) fn unstored(session: &SessionId, audio: &str) -> bool {
    unstored_audio()
        .get(session.0.as_ref())
        .is_some_and(|unstored| unstored.audio.contains(audio))
}

#[cfg(test)]
pub(super) fn sent_audio(session: &SessionId) -> Vec<String> {
    unstored_audio()
        .get(session.0.as_ref())
        .map(|unstored| unstored.audio.iter().cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn settle(runtime: &RuntimeHandle, session: &SessionId, audio: &str) {
    settle_where(runtime, session, |settled| settled == audio);
}

pub(super) fn settle_capture(runtime: &RuntimeHandle, session: &SessionId) {
    settle_where(runtime, session, |settled| settled != SAVED_AUDIO);
}

fn settle_where(runtime: &RuntimeHandle, session: &SessionId, settles: impl Fn(&str) -> bool) {
    let mut sessions = unstored_audio();
    let Some(unstored) = sessions.get_mut(session.0.as_ref()) else {
        return;
    };
    let mut settled: BTreeSet<_> = unstored
        .retrying
        .extract_if(.., |audio| settles(audio))
        .collect();
    let finished = settled.contains(UNFINISHED);
    settled.extend(unstored.audio.extract_if(.., |audio| settles(audio)));
    let held = unstored.held.len();
    unstored.held.retain(|audio| !settled.contains(audio));
    if finished || unstored.held.len() < held {
        let id = setting(&session.0);
        write(
            runtime,
            vec![
                statement(
                    REMOVE,
                    vec![json!(id), json!(json!(settled).to_string())],
                    None,
                ),
                statement(DROP_EMPTY, vec![json!(id)], None),
            ],
        );
    }
    if unstored.is_empty() {
        sessions.remove(session.0.as_ref());
    }
}

pub(super) fn answered_saved_audio(runtime: &RuntimeHandle, session: &SessionId) {
    let id = setting(&session.0);
    write(
        runtime,
        vec![
            statement(
                REMOVE,
                vec![json!(id), json!(json!([SAVED_AUDIO]).to_string())],
                None,
            ),
            statement(
                DROP_ANSWERED,
                vec![
                    json!(id),
                    json!(format!("capture_lifecycle_pending:{}", session.0)),
                ],
                None,
            ),
        ],
    );
}

pub(super) fn keep_saved_audio(session: &SessionId) -> [TransactionStatement; 2] {
    let id = setting(&session.0);
    [
        statement(KEEP_SAVED, vec![json!(id), json!(SAVED_AUDIO)], None),
        statement(DROP_EMPTY, vec![json!(id)], None),
    ]
}

pub(crate) fn hold(runtime: &RuntimeHandle, session: &SessionId) {
    let mut sessions = unstored_audio();
    let Some(unstored) = sessions
        .get_mut(session.0.as_ref())
        .filter(|unstored| !unstored.audio.is_empty())
    else {
        return;
    };
    unstored.held = unstored.audio.clone();
    write(
        runtime,
        vec![statement(
            "INSERT INTO app_settings (id, value_json) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET value_json = (SELECT json_group_array(value) FROM (SELECT value FROM json_each(app_settings.value_json) UNION SELECT value FROM json_each(excluded.value_json)))",
            vec![
                json!(setting(&session.0)),
                json!(json!(unstored.audio).to_string()),
            ],
            None,
        )],
    );
}

pub(super) fn stopped(session: &SessionId) {
    let held = unstored_audio()
        .get(session.0.as_ref())
        .is_some_and(|unstored| unstored.held.contains(SAVED_AUDIO));
    if !held {
        discard_saved_audio(session);
    }
    retry_ended(session);
}

pub(super) fn discard_saved_audio(session: &SessionId) {
    let mut sessions = unstored_audio();
    if let Some(unstored) = sessions.get_mut(session.0.as_ref()) {
        unstored.audio.remove(SAVED_AUDIO);
        unstored.held.remove(SAVED_AUDIO);
        if unstored.is_empty() {
            sessions.remove(session.0.as_ref());
        }
    }
}

pub(crate) fn retry_interrupted(session: &SessionId) {
    if let Some(unstored) = unstored_audio().get_mut(session.0.as_ref()) {
        let retrying = std::mem::take(&mut unstored.retrying);
        unstored.audio.extend(retrying);
    }
}

pub(crate) fn retrying(session: &SessionId) -> bool {
    unstored_audio()
        .get(session.0.as_ref())
        .is_some_and(|unstored| !unstored.retrying.is_empty())
}

pub(crate) fn retry_ended(session: &SessionId) {
    let mut sessions = unstored_audio();
    if let Some(unstored) = sessions.get_mut(session.0.as_ref()) {
        unstored.retrying.clear();
        if unstored.is_empty() {
            sessions.remove(session.0.as_ref());
        }
    }
}

pub(crate) fn forget(session: &SessionId) {
    unstored_audio().remove(session.0.as_ref());
}

fn write(runtime: &RuntimeHandle, statements: Vec<TransactionStatement>) {
    crate::log_err!(runtime.submit(move |services| async move {
        crate::log_err!(services.executor.execute_transaction(statements).await);
        Ok(())
    }));
}

pub(crate) async fn waiting(runtime: &RuntimeHandle, session: &SessionId) -> Result<bool> {
    if let Some(unstored) = unstored_audio().get(session.0.as_ref()) {
        if !unstored.held.is_empty() {
            return Ok(true);
        }
        if unstored.retrying.contains(UNFINISHED) {
            return Ok(false);
        }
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

pub(super) async fn interrupted(runtime: &RuntimeHandle, session: &SessionId) -> Result<bool> {
    let id = format!("capture_lifecycle_pending:{}", session.0);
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
    let id = setting(session);
    sqlx::query(REMOVE)
        .bind(&id)
        .bind(json!([SAVED_AUDIO]).to_string())
        .execute(&mut *transaction)
        .await
        .map_err(failure)?;
    sqlx::query(DROP_ANSWERED)
        .bind(&id)
        .bind(format!("capture_lifecycle_pending:{session}"))
        .execute(transaction)
        .await
        .map(|_| ())
        .map_err(failure)
}

pub(super) enum Retry {
    Capture,
    SavedAudio { words: Result<u64> },
}

pub(super) fn release(
    runtime: &RuntimeHandle,
    session: &SessionId,
) -> Result<Reply<Option<Retry>>> {
    let mut sessions = unstored_audio();
    let held = sessions
        .get(session.0.as_ref())
        .is_some_and(|unstored| !unstored.held.is_empty());
    let id = session.0.clone();
    let reply = runtime.submit(move |services| async move {
        let pool = services.db.pool();
        let stored: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ?")
                .bind(setting(&id))
                .fetch_optional(pool)
                .await
                .map_err(failure)?;
        if stored.is_none() && !held {
            return Ok(None);
        }
        let captures = sqlx::query("UPDATE app_settings SET value_json = CASE WHEN json_valid(value_json) THEN json_remove(value_json, '$.repairFailure') ELSE value_json END WHERE id = ?")
            .bind(format!("capture_lifecycle_pending:{id}"))
            .execute(pool)
            .await
            .map_err(failure)?
            .rows_affected();
        let mut words = None;
        let mut still_waiting = Some(UNFINISHED);
        if captures == 0 {
            let current = super::upload::current_words(&services, &id).await;
            still_waiting = current.is_err().then_some(SAVED_AUDIO);
            words = Some(current);
        }
        if let Some(audio) = still_waiting {
            sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json")
                .bind(setting(&id))
                .bind(json!([audio]).to_string())
                .execute(pool)
                .await
                .map_err(failure)?;
        } else {
            sqlx::query("DELETE FROM app_settings WHERE id = ?")
                .bind(setting(&id))
                .execute(pool)
                .await
                .map_err(failure)?;
        }
        let mut sessions = unstored_audio();
        let retrying = &mut sessions.entry(id.to_string()).or_default().retrying;
        if let Some(words) = words {
            *retrying = BTreeSet::from([SAVED_AUDIO.to_owned()]);
            return Ok(Some(Retry::SavedAudio { words }));
        }
        let stored = stored.and_then(|stored| serde_json::from_str::<Vec<String>>(&stored).ok());
        retrying.extend(stored.unwrap_or_default());
        retrying.insert(UNFINISHED.to_owned());
        Ok(Some(Retry::Capture))
    })?;
    if held && let Some(unstored) = sessions.get_mut(session.0.as_ref()) {
        unstored.held.clear();
        unstored.retrying = std::mem::take(&mut unstored.audio);
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_audio_that_was_stored_or_deleted_stops_waiting_for_a_retry() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("resend.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Budget".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        let id = session.0.clone();
        runtime
            .submit(move |services| async move {
                sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, '{}')")
                    .bind(format!("capture_lifecycle_pending:{id}"))
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        sent(&session, &live("first"));
        hold(&runtime, &session);
        sent(&session, &live("second"));
        settle(&runtime, &session, &live("second"));
        assert!(waiting(&runtime, &session).await.unwrap());
        sent(&session, SAVED_AUDIO);
        stopped(&session);
        assert_eq!(sent_audio(&session), [live("first")]);
        forget(&session);
        assert!(waiting(&runtime, &session).await.unwrap());

        for deleted in [false, true] {
            sent(&session, SAVED_AUDIO);
            hold(&runtime, &session);
            if deleted {
                crate::meeting::upload::delete_audio(
                    &runtime,
                    directory.path().join("audio"),
                    session.clone(),
                )
                .await
                .unwrap();
            } else {
                settle(&runtime, &session, SAVED_AUDIO);
            }
            assert!(sent_audio(&session).is_empty());
            assert!(waiting(&runtime, &session).await.unwrap());
        }

        assert!(matches!(
            release(&runtime, &session)
                .unwrap()
                .receive()
                .await
                .unwrap(),
            Some(Retry::Capture)
        ));
        assert!(!waiting(&runtime, &session).await.unwrap());

        sent(&session, SAVED_AUDIO);
        hold(&runtime, &session);
        settle(&runtime, &session, SAVED_AUDIO);
        assert!(!waiting(&runtime, &session).await.unwrap());

        sent(&session, &live("third"));
        hold(&runtime, &session);
        release(&runtime, &session)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(!waiting(&runtime, &session).await.unwrap());
        assert!(
            !sent(&session, &live("third")),
            "a canceled Retry must not settle audio that was sent before it"
        );
        retry_interrupted(&session);
        hold(&runtime, &session);
        assert!(waiting(&runtime, &session).await.unwrap());

        release(&runtime, &session)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(!waiting(&runtime, &session).await.unwrap());
        forget(&session);
        assert!(
            waiting(&runtime, &session).await.unwrap(),
            "a Retry that the app quit during must wait to be pressed again"
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_saved_recording_keeps_its_retry_when_the_original_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("resend.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let session = runtime
            .create_note("Budget".into())
            .unwrap()
            .receive()
            .await
            .unwrap()
            .summary
            .id;
        sent(&session, SAVED_AUDIO);
        hold(&runtime, &session);
        runtime
            .submit(|services| async move {
                sqlx::query("ALTER TABLE transcripts RENAME TO moved_transcripts")
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let released = release(&runtime, &session).unwrap().receive().await;
        assert!(matches!(
            released,
            Ok(Some(Retry::SavedAudio { words: Err(_) }))
        ));
        forget(&session);
        assert!(waiting(&runtime, &session).await.unwrap());
        runtime.shutdown().await.unwrap();
    }
}
