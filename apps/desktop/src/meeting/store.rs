use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anlg_db_execute::TransactionStatement;
use anlg_listener_core::LiveTranscriptDelta;
use anlg_transcript::{RenderTranscriptHuman, RenderTranscriptRequest, RenderedTranscriptSegment};
use desktop_runtime::{
    CancellationToken, Reply, Result, RuntimeHandle, ServiceError, Services, SessionId,
};
use serde_json::{Value, json};

use super::model::{
    Interval, MAX_SNAPSHOT_BYTES, Transcript, Word, failure, recovered_additions, validate_delta,
};

#[derive(Clone)]
pub struct TranscriptStore(pub RuntimeHandle);

pub struct SessionTranscript {
    pub segments: Vec<Arc<RenderedTranscriptSegment>>,
    pub transcripts: Vec<Transcript>,
    pub self_identity: super::speaker::SelfIdentity,
    pub speaker_context: Option<anlg_transcript::SpeakerContext>,
}

#[derive(Clone)]
pub struct SpeakerAssignment {
    pub transcript_id: Arc<str>,
    pub anchor: String,
    pub human_id: String,
    pub scope: SpeakerScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitSourceWord {
    pub id: String,
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub channel: i32,
}

impl From<&Word> for SplitSourceWord {
    fn from(word: &Word) -> Self {
        Self {
            id: word.id.clone(),
            text: word.text.clone(),
            start_ms: word.start_ms,
            end_ms: word.end_ms,
            channel: word.channel,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentTextCommit {
    pub revision: i64,
    pub words: Vec<SplitSourceWord>,
    pub alignment_baseline: std::collections::HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitExpectedSource {
    pub words: Vec<SplitSourceWord>,
    pub pending_save_texts: Vec<String>,
    pub segment_key: Option<anlg_transcript::SegmentKey>,
    pub alignment_baseline: std::collections::HashMap<String, String>,
}

#[derive(Clone)]
pub struct SpeakerSplit {
    pub transcript_id: Arc<str>,
    pub word_ids: Vec<String>,
    pub text: String,
    pub range: std::ops::Range<usize>,
    pub human_id: String,
    pub expected_source: SplitExpectedSource,
}

#[derive(Clone)]
pub enum SpeakerScope {
    All {
        channel: i32,
        speaker_index: i32,
    },
    AllUnnumbered {
        key: anlg_transcript::SegmentKey,
        speaker_label: String,
    },
    Segment {
        word_ids: Vec<String>,
    },
}

impl TranscriptStore {
    pub fn load(
        &self,
        session: SessionId,
        cancel: CancellationToken,
    ) -> Result<Reply<SessionTranscript>> {
        self.load_session(session, cancel, true)
    }

    pub fn load_folded(
        &self,
        session: SessionId,
        cancel: CancellationToken,
    ) -> Result<Reply<SessionTranscript>> {
        self.load_session(session, cancel, false)
    }

    fn load_session(
        &self,
        session: SessionId,
        cancel: CancellationToken,
        replay: bool,
    ) -> Result<Reply<SessionTranscript>> {
        self.0.read(cancel, move |services| async move {
            let rows = services.executor.execute(
                "SELECT id, source, metadata_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL AND EXISTS (SELECT 1 FROM sessions WHERE id = transcripts.session_id AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))) ORDER BY started_at_ms, created_at, id".into(),
                vec![json!(session), super::access::param()],
            ).await.map_err(failure)?;
            let mut transcripts = Vec::new();
            let mut entries_meta = Vec::with_capacity(rows.len());
            for row in rows {
                let id = string(&row, "id")?;
                entries_meta.push((
                    super::speaker::parse_metadata_self_override(row["metadata_json"].as_str()),
                    !super::speaker::is_imported_source(row["source"].as_str()),
                ));
                transcripts.push(load_snapshot(&services, id.into(), replay).await?);
            }
            let self_identity = super::speaker::load_self_identity(&services).await?;
            let speaker_context =
                super::speaker::load_session_speaker_context(&services, &session.0).await?;
            let humans = services.executor.execute(
                "SELECT DISTINCT h.id AS human_id, h.name FROM humans h WHERE h.deleted_at IS NULL AND (EXISTS (SELECT 1 FROM session_participants p WHERE p.session_id = ? AND p.human_id = h.id AND p.deleted_at IS NULL) OR EXISTS (SELECT 1 FROM transcripts t WHERE t.session_id = ? AND t.deleted_at IS NULL AND json_valid(t.metadata_json) AND json_extract(t.metadata_json, '$.self_human_id') = h.id) OR EXISTS (SELECT 1 FROM transcripts t, json_each(t.speaker_hints_json) j WHERE t.session_id = ? AND t.deleted_at IS NULL AND json_valid(j.value) AND json_valid(json_extract(j.value, '$.value')) AND json_extract(json_extract(j.value, '$.value'), '$.human_id') = h.id))".into(),
                vec![json!(session), json!(session), json!(session)],
            ).await.map_err(failure)?;
            let mut humans = humans.into_iter().map(|row| serde_json::from_value::<RenderTranscriptHuman>(row).map_err(failure)).collect::<Result<Vec<_>>>()?;
            if let Some(self_human) = self_identity.render_human()
                && !humans.iter().any(|human| human.human_id == self_human.human_id)
            {
                humans.push(self_human);
            }
            let entries = transcripts
                .iter()
                .zip(entries_meta)
                .map(|(transcript, (self_human_id, default_direct_mic_self))| {
                    Ok(super::speaker::RenderTranscriptEntry {
                        input: transcript.render_input()?,
                        self_human_id,
                        default_direct_mic_self,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let segments = super::speaker::render_session_transcript_segments(
                entries,
                speaker_context.clone(),
                self_identity.human_id.clone(),
                humans,
            );
            Ok(SessionTranscript {
                segments: segments.into_iter().map(Arc::new).collect(),
                transcripts,
                self_identity,
                speaker_context,
            })
        })
    }

    pub fn snapshot(&self, id: Arc<str>) -> Result<Reply<Transcript>> {
        self.0
            .submit(move |services| async move { load(&services, id).await })
    }

    pub fn journal(
        &self,
        id: Arc<str>,
        operation: Arc<str>,
        mut delta: LiveTranscriptDelta,
    ) -> Result<Reply<()>> {
        validate_delta(&delta)?;
        delta.partials.clear();
        self.0.submit(
            move |services| async move { journal(&services, &id, &operation, &delta).await },
        )
    }

    pub fn fold(&self, id: Arc<str>) -> Result<Reply<()>> {
        self.mutate(id, |_| Ok(()))
    }

    pub fn edit_word(
        &self,
        id: Arc<str>,
        expected: Word,
        text: Option<String>,
    ) -> Result<Reply<()>> {
        self.mutate(id, move |snapshot| {
            let index = snapshot
                .words
                .iter()
                .position(|word| word.id == expected.id)
                .ok_or(ServiceError::Conflict)?;
            if snapshot.words[index] != expected {
                return Err(ServiceError::Conflict);
            }
            match &text {
                Some(text) => snapshot.words[index].text = text.clone(),
                None => {
                    remove_word_hints(
                        &mut snapshot.hints,
                        &HashSet::from([expected.id.as_str()]),
                        snapshot.words.iter().map(|word| {
                            (
                                word.id.as_str(),
                                i64::from(word.channel),
                                word.extra.get("speaker_index").and_then(Value::as_i64),
                            )
                        }),
                    )?;
                    snapshot.words.remove(index);
                }
            }
            Ok(())
        })
    }

    pub fn edit_segment_text(
        &self,
        id: Arc<str>,
        word_ids: Vec<String>,
        text: String,
        alignment_baseline: std::collections::HashMap<String, String>,
        expected_source: Option<SplitExpectedSource>,
    ) -> Result<Reply<SegmentTextCommit>> {
        self.0.submit(move |services| async move {
            for _ in 0..5 {
                let mut snapshot = load(&services, id.clone()).await?;
                let mut effective_baseline = if let Some(expected) = &expected_source {
                    let selected_ids: std::collections::HashSet<&str> =
                        word_ids.iter().map(String::as_str).collect();
                    let mut selected: Vec<usize> = snapshot
                        .words
                        .iter()
                        .enumerate()
                        .filter(|(_, word)| selected_ids.contains(word.id.as_str()))
                        .map(|(index, _)| index)
                        .collect();
                    selected.sort_by_key(|&index| snapshot.words[index].start_ms);
                    let selected_words: Vec<&Word> = selected
                        .iter()
                        .map(|&index| &snapshot.words[index])
                        .collect();
                    validate_split_source(&snapshot, &selected_words, expected)?.alignment_baseline
                } else {
                    alignment_baseline.clone()
                };
                let updated =
                    segment_text(&mut snapshot.words, &word_ids, &text, &effective_baseline);
                advance_alignment_baseline(&mut effective_baseline, &updated);
                let committed_revision = snapshot.revision + 1;
                match save(&services, snapshot).await {
                    Err(ServiceError::Conflict) => continue,
                    Ok(()) => {
                        return Ok(SegmentTextCommit {
                            revision: committed_revision,
                            words: updated,
                            alignment_baseline: effective_baseline,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(ServiceError::Conflict)
        })
    }

    pub fn repair(
        &self,
        id: Arc<str>,
        before: Vec<Word>,
        recovered: Vec<Word>,
        hints: Vec<Value>,
        gaps: Vec<Interval>,
    ) -> Result<Reply<()>> {
        self.mutate(id, move |snapshot| {
            let additions = recovered_additions(recovered.clone(), &before, &snapshot.words, &gaps);
            let ids: std::collections::HashSet<_> =
                additions.iter().map(|word| word.id.as_str()).collect();
            snapshot.hints.extend(
                hints
                    .iter()
                    .filter(|hint| hint["word_id"].as_str().is_some_and(|id| ids.contains(id)))
                    .cloned(),
            );
            snapshot.words.extend(additions);
            snapshot.words.sort_by_key(|word| word.start_ms);
            Ok(())
        })
    }

    pub fn assign(&self, assignment: SpeakerAssignment) -> Result<Reply<()>> {
        self.0.submit(move |services| async move {
            for _ in 0..5 {
                let mut snapshot = load(&services, assignment.transcript_id.clone()).await?;
                let (speaker_context, self_identity, default_direct_mic_self) =
                    load_transcript_render_context(&services, &assignment.transcript_id).await?;
                apply_assignment(
                    &mut snapshot,
                    &assignment,
                    speaker_context,
                    &self_identity,
                    default_direct_mic_self,
                )?;
                match save(&services, snapshot).await {
                    Err(ServiceError::Conflict) => continue,
                    result => return result,
                }
            }
            Err(ServiceError::Conflict)
        })
    }

    pub fn clear(&self, session: SessionId) -> Result<Reply<()>> {
        self.0.submit(move |services| async move {
            let pending_id = format!("capture_lifecycle_pending:{}", session.0);
            let open_notes = super::access::param();
            let open_notes = open_notes.as_str().unwrap_or("[]");
            let session_id: &str = &session.0;
            let mut transaction = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let result = async {
                let accessible: Option<i64> = sqlx::query_scalar(
                    "SELECT CASE WHEN locked = 0 OR id IN (SELECT value FROM json_each(?)) THEN 1 ELSE 0 END
                     FROM sessions
                     WHERE id = ? AND deleted_at IS NULL
                     LIMIT 1",
                )
                .bind(open_notes)
                .bind(session_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(failure)?;
                match accessible {
                    Some(1) => {}
                    Some(_) => {
                        return Err(failure(
                            "Unlock this note before clearing its transcript.",
                        ));
                    }
                    None => {
                        return Err(failure("This note is unavailable."));
                    }
                }
                let has_pending: Option<i64> =
                    sqlx::query_scalar("SELECT 1 FROM app_settings WHERE id = ? LIMIT 1")
                        .bind(&pending_id)
                        .fetch_optional(&mut *transaction)
                        .await
                        .map_err(failure)?;
                if has_pending.is_some() {
                    return Err(failure(
                        "Finish or discard the pending recording before clearing its transcript.",
                    ));
                }
                sqlx::query(
                    "DELETE FROM transcript_live_state
                     WHERE transcript_id IN (
                         SELECT id FROM transcripts WHERE session_id = ? AND deleted_at IS NULL
                     )",
                )
                .bind(session_id)
                .execute(&mut *transaction)
                .await
                .map_err(failure)?;
                sqlx::query(
                    "UPDATE transcripts
                     SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     WHERE session_id = ? AND deleted_at IS NULL",
                )
                .bind(session_id)
                .execute(&mut *transaction)
                .await
                .map_err(failure)?;
                Ok(())
            }
            .await;
            match result {
                Ok(()) => transaction.commit().await.map_err(failure),
                Err(error) => {
                    let _ = transaction.rollback().await;
                    Err(error)
                }
            }
        })
    }

    pub fn assign_participant(
        &self,
        session: SessionId,
        assignment: SpeakerAssignment,
        previous_human: Option<String>,
        new_name: Option<String>,
    ) -> Result<Reply<()>> {
        self.assign_participants(session, vec![assignment], previous_human, new_name)
    }

    pub fn assign_participants(
        &self,
        session: SessionId,
        assignments: Vec<SpeakerAssignment>,
        previous_human: Option<String>,
        new_name: Option<String>,
    ) -> Result<Reply<()>> {
        self.0.submit(move |services| async move {
            let human_id = assignments.first().ok_or(ServiceError::Conflict)?.human_id.clone();
            if assignments.iter().any(|assignment| assignment.human_id != human_id) {
                return Err(ServiceError::Conflict);
            }
            let rows = services.executor.execute(
                "SELECT id, source, metadata_json FROM transcripts WHERE session_id = ? AND deleted_at IS NULL ORDER BY started_at_ms, created_at, id".into(),
                vec![json!(session)],
            ).await.map_err(failure)?;
            if !assignments.iter().all(|assignment| rows.iter().any(|row| row["id"].as_str() == Some(&assignment.transcript_id))) {
                return Err(ServiceError::Conflict);
            }
            let mut statements = Vec::new();
            if let Some(name) = new_name {
                if name.trim().is_empty() || name.len() > 512 { return Err(failure("Enter a name up to 512 bytes.")); }
                statements.push(statement(
                    "INSERT INTO humans (id, workspace_id, owner_user_id, name) SELECT ?, workspace_id, owner_user_id, ? FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))",
                    vec![json!(human_id), json!(name.trim()), json!(session), super::access::param()], Some(1)));
            }
            statements.push(statement(
                "INSERT INTO session_participants (id, workspace_id, owner_user_id, session_id, human_id, display_name) SELECT ?, s.workspace_id, s.owner_user_id, s.id, h.id, h.name FROM sessions s JOIN humans h ON h.id = ? AND h.deleted_at IS NULL WHERE s.id = ? AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?))) AND NOT EXISTS (SELECT 1 FROM session_participants p WHERE p.session_id = s.id AND p.human_id = h.id AND p.deleted_at IS NULL)",
                vec![json!(uuid::Uuid::new_v4().to_string()), json!(human_id), json!(session), super::access::param()], None));
            let has_unnumbered_all = assignments
                .iter()
                .any(|assignment| matches!(assignment.scope, SpeakerScope::AllUnnumbered { .. }));
            let self_identity = if has_unnumbered_all || previous_human.is_some() {
                super::speaker::load_self_identity(&services).await?
            } else {
                super::speaker::SelfIdentity::default()
            };
            let speaker_context = if has_unnumbered_all || previous_human.is_some() {
                super::speaker::load_session_speaker_context(&services, &session.0).await?
            } else {
                None
            };
            let mut snapshots = Vec::with_capacity(rows.len());
            let mut transcript_meta = Vec::with_capacity(rows.len());
            for row in rows {
                let id: Arc<str> = string(&row, "id")?.into();
                transcript_meta.push((
                    super::speaker::parse_metadata_self_override(row["metadata_json"].as_str()),
                    !super::speaker::is_imported_source(row["source"].as_str()),
                ));
                snapshots.push(load(&services, id).await?);
            }
            let rendered_session = if has_unnumbered_all {
                let mut hint_human_ids: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                for (snapshot, (transcript_self_id, _)) in snapshots.iter().zip(&transcript_meta) {
                    if let super::speaker::TranscriptSelfOverride::Human(id) = transcript_self_id {
                        hint_human_ids.insert(id.clone());
                    }
                    for hint in &snapshot.hints {
                        if let Ok(value) = super::model::hint_value(hint)
                            && let Some(id) = value["human_id"].as_str().filter(|id| !id.is_empty())
                        {
                            hint_human_ids.insert(id.to_owned());
                        }
                    }
                }
                let hint_ids_json =
                    serde_json::to_string(&hint_human_ids.into_iter().collect::<Vec<_>>())
                        .map_err(failure)?;
                let human_rows = services.executor.execute(
                    "SELECT DISTINCT h.id AS human_id, h.name FROM humans h WHERE h.deleted_at IS NULL AND (EXISTS (SELECT 1 FROM session_participants p WHERE p.session_id = ? AND p.human_id = h.id AND p.deleted_at IS NULL) OR h.id IN (SELECT value FROM json_each(?)))".into(),
                    vec![json!(session), json!(hint_ids_json)],
                ).await.map_err(failure)?;
                let mut humans = human_rows
                    .into_iter()
                    .map(|row| serde_json::from_value::<RenderTranscriptHuman>(row).map_err(failure))
                    .collect::<Result<Vec<_>>>()?;
                if let Some(self_human) = self_identity.render_human()
                    && !humans.iter().any(|human| human.human_id == self_human.human_id)
                {
                    humans.push(self_human);
                }
                let entries = snapshots
                    .iter()
                    .zip(&transcript_meta)
                    .map(|(snapshot, (transcript_self_id, default_direct_mic_self))| {
                        Ok(super::speaker::RenderTranscriptEntry {
                            input: snapshot.render_input()?,
                            self_human_id: transcript_self_id.clone(),
                            default_direct_mic_self: *default_direct_mic_self,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Some(super::speaker::render_session_transcript_segments(
                    entries,
                    speaker_context.clone(),
                    self_identity.human_id.clone(),
                    humans,
                ))
            } else {
                None
            };
            let transcript_meta_by_id: std::collections::HashMap<
                Arc<str>,
                (super::speaker::TranscriptSelfOverride, bool),
            > = snapshots
                .iter()
                .zip(&transcript_meta)
                .map(|(snapshot, (override_id, default_mic))| {
                    (snapshot.id.clone(), (override_id.clone(), *default_mic))
                })
                .collect();
            for (snapshot, (transcript_self_id, default_direct_mic_self)) in
                snapshots.iter_mut().zip(&transcript_meta)
            {
                let id = snapshot.id.clone();
                let own: Vec<&SpeakerAssignment> = assignments.iter().filter(|assignment| assignment.transcript_id == id).collect();
                if !own.is_empty() {
                    let snapshot_words: std::collections::HashSet<&str> = snapshot
                        .words
                        .iter()
                        .map(|word| word.id.as_str())
                        .collect();
                    let resolved: Vec<SpeakerAssignment> = own
                        .into_iter()
                        .map(|assignment| match &assignment.scope {
                            SpeakerScope::AllUnnumbered { key, speaker_label } => {
                                let word_ids = rendered_session
                                    .as_deref()
                                    .map(|rendered| {
                                        same_speaker_word_ids_in_transcript(
                                            rendered,
                                            &snapshot_words,
                                            &assignment.anchor,
                                            key,
                                            speaker_label,
                                        )
                                    })
                                    .unwrap_or_default();
                                SpeakerAssignment {
                                    transcript_id: assignment.transcript_id.clone(),
                                    anchor: assignment.anchor.clone(),
                                    human_id: assignment.human_id.clone(),
                                    scope: SpeakerScope::Segment { word_ids },
                                }
                            }
                            _ => assignment.clone(),
                        })
                        .collect();
                    for assignment in &resolved {
                        apply_assignment(
                            snapshot,
                            assignment,
                            speaker_context.clone(),
                            &self_identity,
                            *default_direct_mic_self,
                        )?;
                    }
                } else if let Some(previous) = &previous_human {
                    let rendered = super::speaker::render_session_transcript_segments(
                        vec![super::speaker::RenderTranscriptEntry {
                            input: snapshot.render_input()?,
                            self_human_id: transcript_self_id.clone(),
                            default_direct_mic_self: *default_direct_mic_self,
                        }],
                        speaker_context.clone(),
                        self_identity.human_id.clone(),
                        self_identity.render_human().into_iter().collect(),
                    );
                    let ids: Vec<String> = rendered.into_iter()
                        .filter(|segment| segment.key.speaker_human_id.as_ref() == Some(previous))
                        .flat_map(|segment| segment.words.into_iter().filter_map(|word| word.id)).collect();
                    let Some(anchor) = ids.first().cloned() else { continue };
                    apply_assignment(
                        snapshot,
                        &SpeakerAssignment {
                            transcript_id: id,
                            anchor,
                            human_id: human_id.clone(),
                            scope: SpeakerScope::Segment { word_ids: ids },
                        },
                        speaker_context.clone(),
                        &self_identity,
                        *default_direct_mic_self,
                    )?;
                } else if let Some(rendered) = rendered_session.as_deref() {
                    let snapshot_words: std::collections::HashSet<&str> = snapshot
                        .words
                        .iter()
                        .map(|word| word.id.as_str())
                        .collect();
                    let mut word_ids = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for assignment in &assignments {
                        if let SpeakerScope::AllUnnumbered { key, speaker_label } = &assignment.scope
                        {
                            let (target_key, target_label, target_provisional) =
                                resolved_speaker_target(
                                    rendered,
                                    &assignment.anchor,
                                    key,
                                    speaker_label,
                                );
                            let Some((source_self_override, source_default_direct_mic_self)) =
                                transcript_meta_by_id.get(&assignment.transcript_id)
                            else {
                                continue;
                            };
                            if !can_expand_unnumbered_across_transcripts(
                                target_key,
                                source_self_override,
                                *source_default_direct_mic_self,
                                transcript_self_id,
                                *default_direct_mic_self,
                            ) {
                                continue;
                            }
                            for word_id in matching_speaker_word_ids(
                                rendered,
                                &snapshot_words,
                                target_key,
                                target_label,
                                target_provisional,
                            ) {
                                if seen.insert(word_id.clone()) {
                                    word_ids.push(word_id);
                                }
                            }
                        }
                    }
                    let Some(anchor) = word_ids.first().cloned() else {
                        continue;
                    };
                    apply_assignment(
                        snapshot,
                        &SpeakerAssignment {
                            transcript_id: id,
                            anchor,
                            human_id: human_id.clone(),
                            scope: SpeakerScope::Segment { word_ids },
                        },
                        speaker_context.clone(),
                        &self_identity,
                        *default_direct_mic_self,
                    )?;
                } else { continue; }
                statements.extend(save_statements(snapshot)?);
            }
            services.executor.execute_transaction(statements).await.map_err(|error| match error {
                anlg_db_execute::Error::UnexpectedRowsAffected { .. } => ServiceError::Conflict,
                error => failure(error),
            })?;
            Ok(())
        })
    }

    pub fn split_speaker(
        &self,
        session: SessionId,
        split: SpeakerSplit,
        new_name: Option<String>,
    ) -> Result<Reply<(i64, usize)>> {
        self.0.submit(move |services| async move {
            if let Some(name) = &new_name
                && (name.trim().is_empty() || name.len() > 512)
            {
                return Err(failure("Enter a name up to 512 bytes."));
            }
            let belongs = services
                .executor
                .execute(
                    "SELECT 1 FROM transcripts WHERE id = ? AND session_id = ? AND deleted_at IS NULL LIMIT 1"
                        .into(),
                    vec![json!(split.transcript_id), json!(session)],
                )
                .await
                .map_err(failure)?;
            if belongs.is_empty() {
                return Err(ServiceError::Conflict);
            }
            for _ in 0..5 {
                let mut snapshot = load(&services, split.transcript_id.clone()).await?;
                let assigned = split_segment_speaker(
                    &mut snapshot,
                    &split.word_ids,
                    &split.text,
                    split.range.clone(),
                    &split.human_id,
                    Some(&split.expected_source),
                )?;
                if assigned.is_none() && new_name.is_none() {
                    return Ok((snapshot.revision, 0));
                }
                let mut statements = Vec::new();
                if let Some(name) = &new_name {
                    statements.push(statement(
                        "INSERT INTO humans (id, workspace_id, owner_user_id, name) SELECT ?, workspace_id, owner_user_id, ? FROM sessions WHERE id = ? AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?)))",
                        vec![
                            json!(split.human_id),
                            json!(name.trim()),
                            json!(session),
                            super::access::param(),
                        ],
                        Some(1),
                    ));
                }
                statements.push(statement(
                    "INSERT INTO session_participants (id, workspace_id, owner_user_id, session_id, human_id, display_name) SELECT ?, s.workspace_id, s.owner_user_id, s.id, h.id, h.name FROM sessions s JOIN humans h ON h.id = ? AND h.deleted_at IS NULL WHERE s.id = ? AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?))) AND NOT EXISTS (SELECT 1 FROM session_participants p WHERE p.session_id = s.id AND p.human_id = h.id AND p.deleted_at IS NULL)",
                    vec![
                        json!(uuid::Uuid::new_v4().to_string()),
                        json!(split.human_id),
                        json!(session),
                        super::access::param(),
                    ],
                    None,
                ));
                let committed_revision = snapshot.revision + 1;
                statements.extend(save_statements(&snapshot)?);
                match services.executor.execute_transaction(statements).await {
                    Ok(_) => return Ok((committed_revision, assigned.unwrap_or(0))),
                    Err(anlg_db_execute::Error::UnexpectedRowsAffected { .. }) => continue,
                    Err(error) => return Err(failure(error)),
                }
            }
            Err(ServiceError::Conflict)
        })
    }

    pub fn merge(
        &self,
        id: Arc<str>,
        human_id: Option<String>,
        speaker_index: Option<i32>,
        word_ids: Vec<String>,
    ) -> Result<Reply<()>> {
        let transcript_id = id.clone();
        self.mutate(id, move |snapshot| {
            let Some(anchor) = word_ids.first().cloned() else {
                return Ok(());
            };
            match (&human_id, speaker_index) {
                (Some(human_id), _) => apply_assignment(
                    snapshot,
                    &SpeakerAssignment {
                        transcript_id: transcript_id.clone(),
                        anchor,
                        human_id: human_id.clone(),
                        scope: SpeakerScope::Segment {
                            word_ids: word_ids.clone(),
                        },
                    },
                    None,
                    &super::speaker::SelfIdentity::default(),
                    true,
                ),
                (None, Some(speaker_index)) => {
                    unify_speaker_index(snapshot, &word_ids, speaker_index);
                    Ok(())
                }
                (None, None) => Ok(()),
            }
        })
    }

    fn mutate<F>(&self, id: Arc<str>, mutation: F) -> Result<Reply<()>>
    where
        F: Fn(&mut Transcript) -> Result<()> + Send + 'static,
    {
        self.0.submit(move |services| async move {
            for _ in 0..5 {
                let mut snapshot = load(&services, id.clone()).await?;
                mutation(&mut snapshot)?;
                match save(&services, snapshot).await {
                    Err(ServiceError::Conflict) => continue,
                    result => return result,
                }
            }
            Err(ServiceError::Conflict)
        })
    }
}

fn segment_text(
    words: &mut [Word],
    word_ids: &[String],
    text: &str,
    alignment_baseline: &std::collections::HashMap<String, String>,
) -> Vec<SplitSourceWord> {
    let selected_ids: std::collections::HashSet<&str> =
        word_ids.iter().map(String::as_str).collect();
    let mut selected: Vec<usize> = words
        .iter()
        .enumerate()
        .filter(|(_, word)| selected_ids.contains(word.id.as_str()))
        .map(|(index, _)| index)
        .collect();
    if selected.is_empty() {
        return Vec::new();
    }
    selected.sort_by_key(|&index| words[index].start_ms);
    let tokens = token_spans(text);
    let spans = if tokens.is_empty() {
        vec![None; selected.len()]
    } else {
        let selected_words: Vec<&Word> = selected.iter().map(|&index| &words[index]).collect();
        align_words_to_text_spans(&selected_words, text, &tokens, alignment_baseline)
    };
    let mut updated = Vec::with_capacity(selected.len());
    for (index, span) in selected.into_iter().zip(spans) {
        let next = span.map_or_else(String::new, |span| normalize_whitespace(&text[span]));
        if words[index].text != next {
            words[index].text = next;
        }
        updated.push(SplitSourceWord::from(&words[index]));
    }
    updated
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn token_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut start = None;
    for (byte, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(begin) = start.take() {
                spans.push(begin..byte);
            }
        } else if start.is_none() {
            start = Some(byte);
        }
    }
    if let Some(begin) = start {
        spans.push(begin..text.len());
    }
    spans
}

fn interpolate_ms(
    start_ms: i64,
    end_ms: i64,
    span_start: usize,
    span_end: usize,
    offset: usize,
) -> i64 {
    if offset <= span_start || span_end <= span_start {
        return start_ms;
    }
    if offset >= span_end {
        return end_ms;
    }
    let duration = (end_ms - start_ms).max(0) as f64;
    let ratio = (offset - span_start) as f64 / (span_end - span_start) as f64;
    (start_ms + (duration * ratio).round() as i64).clamp(start_ms, end_ms.max(start_ms))
}

fn segment_ids(value: &mut Value) -> Option<&mut Vec<Value>> {
    if value["scope"] == "segment" {
        value.get_mut("word_ids")?.as_array_mut()
    } else if value["scope"]["kind"] == "words" {
        value["scope"].get_mut("word_ids")?.as_array_mut()
    } else {
        None
    }
}

pub(super) fn propagate_split_word_hints(
    hints: &mut Vec<Value>,
    cloned_from: &[(String, Vec<String>)],
) {
    if cloned_from.is_empty() {
        return;
    }
    let clone_map: std::collections::HashMap<&str, &[String]> = cloned_from
        .iter()
        .map(|(original, added)| (original.as_str(), added.as_slice()))
        .collect();
    let mut extra_hints = Vec::new();
    for hint in hints.iter_mut() {
        match hint["type"].as_str() {
            Some("provider_speaker_index") => {
                if let Some(word_id) = hint["word_id"].as_str()
                    && let Some(added) = clone_map.get(word_id)
                {
                    let value = hint["value"].clone();
                    for new_id in *added {
                        extra_hints.push(json!({
                            "id": format!("{new_id}:provider_speaker_index"),
                            "word_id": new_id,
                            "type": "provider_speaker_index",
                            "value": value.clone(),
                        }));
                    }
                }
            }
            Some("automatic_speaker_assignment" | "user_speaker_assignment") => {
                let Ok(mut existing) = super::model::hint_value(hint) else {
                    continue;
                };
                let Some(ids) = segment_ids(&mut existing) else {
                    continue;
                };
                let mut updated = Vec::with_capacity(ids.len());
                let mut seen: std::collections::HashSet<String> =
                    std::collections::HashSet::with_capacity(ids.len());
                let mut changed = false;
                for id in ids.iter().filter_map(Value::as_str) {
                    if seen.insert(id.to_owned()) {
                        updated.push(id.to_owned());
                    }
                    if let Some(added) = clone_map.get(id) {
                        for new_id in *added {
                            if seen.insert(new_id.clone()) {
                                updated.push(new_id.clone());
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    *ids = updated.into_iter().map(Value::String).collect();
                    hint["value"] = Value::String(existing.to_string());
                }
            }
            _ => {}
        }
    }
    hints.extend(extra_hints);
}

fn three_way_split_times(
    start_ms: i64,
    end_ms: i64,
    split_ceiling: i64,
    word_start: usize,
    word_end: usize,
    sel_start: usize,
    sel_end: usize,
) -> (i64, i64) {
    let raw_t1 = interpolate_ms(start_ms, end_ms, word_start, word_end, sel_start);
    let raw_t2 = interpolate_ms(start_ms, end_ms, word_start, word_end, sel_end);
    let mut t1 = raw_t1.min(split_ceiling);
    let mut t2 = raw_t2.min(split_ceiling).max(t1);
    if t1 == t2 && split_ceiling > start_ms {
        t1 = interpolate_ms(start_ms, split_ceiling, word_start, word_end, sel_start);
        t2 = interpolate_ms(start_ms, split_ceiling, word_start, word_end, sel_end);
        if t2 <= t1 {
            if t1 < split_ceiling {
                t2 = t1 + 1;
            } else {
                t1 = split_ceiling - 1;
                t2 = split_ceiling;
            }
        }
    }
    (t1, t2)
}

fn lcs_anchors<'a>(orig: &[(&'a str, usize, bool)], edited: &[&'a str]) -> Vec<(usize, usize)> {
    let m = orig.len();
    let n = edited.len();
    let cols = n + 1;
    let mut dp = vec![(0u32, 0u32); (m + 1) * cols];
    for i in (0..m).rev() {
        let live = u32::from(!orig[i].2);
        for j in (0..n).rev() {
            let skip = dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)]);
            dp[i * cols + j] = if orig[i].0 == edited[j] {
                let (next_live, next_total) = dp[(i + 1) * cols + (j + 1)];
                skip.max((next_live + live, next_total + 1))
            } else {
                skip
            };
        }
    }
    let mut anchors = Vec::with_capacity(dp[0].1 as usize);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        let live = u32::from(!orig[i].2);
        if orig[i].0 == edited[j] {
            let (next_live, next_total) = dp[(i + 1) * cols + (j + 1)];
            if dp[i * cols + j] == (next_live + live, next_total + 1) {
                anchors.push((i, j));
                i += 1;
                j += 1;
                continue;
            }
        }
        if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors
}

fn assign_gap(
    orig_gap: &[(&str, usize, bool)],
    new_len: usize,
    left_owner: Option<usize>,
    right_owner: Option<usize>,
    owners: &mut Vec<usize>,
) {
    if new_len == 0 {
        return;
    }
    let live_owners: Vec<usize> = orig_gap
        .iter()
        .filter(|(_, _, ghost)| !*ghost)
        .map(|(_, owner, _)| *owner)
        .collect();
    if !live_owners.is_empty() {
        let og = live_owners.len();
        for t in 0..new_len {
            let index = ((t as u128 * og as u128) / new_len as u128) as usize;
            owners.push(live_owners[index]);
        }
        return;
    }
    if let Some(owner) = left_owner.or(right_owner) {
        owners.extend(std::iter::repeat_n(owner, new_len));
        return;
    }
    if !orig_gap.is_empty() {
        let og = orig_gap.len();
        for t in 0..new_len {
            let index = ((t as u128 * og as u128) / new_len as u128) as usize;
            owners.push(orig_gap[index].1);
        }
        return;
    }
    owners.extend(std::iter::repeat_n(0, new_len));
}

fn filter_ghost_anchors(
    orig: &[(&str, usize, bool)],
    new_len: usize,
    anchors: Vec<(usize, usize)>,
) -> Vec<(usize, usize)> {
    fn keep_gap_ghosts(
        orig: &[(&str, usize, bool)],
        o_start: usize,
        o_end: usize,
        n_start: usize,
        n_end: usize,
        gap_anchors: &[(usize, usize)],
        kept: &mut Vec<(usize, usize)>,
    ) {
        if gap_anchors.is_empty()
            || gap_anchors.len() != n_end - n_start
            || orig[o_start..o_end].iter().any(|(_, _, ghost)| !*ghost)
        {
            return;
        }
        let mut total_by_word: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        for &(_, word_pos, _) in &orig[o_start..o_end] {
            *total_by_word.entry(word_pos).or_insert(0) += 1;
        }
        let mut matched_by_word: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        for &(oi, _) in gap_anchors {
            *matched_by_word.entry(orig[oi].1).or_insert(0) += 1;
        }
        if matched_by_word
            .iter()
            .all(|(word_pos, count)| total_by_word.get(word_pos) == Some(count))
        {
            kept.extend_from_slice(gap_anchors);
        }
    }

    let mut kept = Vec::with_capacity(anchors.len());
    let mut anchor_start = 0;
    let mut o_start = 0;
    let mut n_start = 0;
    for (idx, &(oi, ni)) in anchors.iter().enumerate() {
        if !orig[oi].2 {
            keep_gap_ghosts(
                orig,
                o_start,
                oi,
                n_start,
                ni,
                &anchors[anchor_start..idx],
                &mut kept,
            );
            kept.push((oi, ni));
            o_start = oi + 1;
            n_start = ni + 1;
            anchor_start = idx + 1;
        }
    }
    keep_gap_ghosts(
        orig,
        o_start,
        orig.len(),
        n_start,
        new_len,
        &anchors[anchor_start..],
        &mut kept,
    );
    kept
}

fn align_words_to_text_spans(
    words: &[&Word],
    text: &str,
    tokens: &[std::ops::Range<usize>],
    alignment_baseline: &std::collections::HashMap<String, String>,
) -> Vec<Option<std::ops::Range<usize>>> {
    let mut orig_tokens: Vec<(&str, usize, bool)> = Vec::new();
    for (word_pos, word) in words.iter().enumerate() {
        let mut emitted = false;
        for tok in word.text.split_whitespace() {
            orig_tokens.push((tok, word_pos, false));
            emitted = true;
        }
        if !emitted && let Some(remembered) = alignment_baseline.get(&word.id) {
            for tok in remembered.split_whitespace() {
                orig_tokens.push((tok, word_pos, true));
            }
        }
    }
    let new_tokens: Vec<&str> = tokens.iter().map(|span| &text[span.clone()]).collect();
    let owners = token_owners(&orig_tokens, &new_tokens, words.len());
    let mut spans: Vec<Option<std::ops::Range<usize>>> = vec![None; words.len()];
    for (token_span, owner) in tokens.iter().zip(owners) {
        match &mut spans[owner] {
            Some(existing) => existing.end = token_span.end,
            slot => *slot = Some(token_span.clone()),
        }
    }
    spans
}

pub(super) fn token_owners(
    orig_tokens: &[(&str, usize, bool)],
    new_tokens: &[&str],
    word_count: usize,
) -> Vec<usize> {
    let mut owners: Vec<usize> = Vec::with_capacity(new_tokens.len());

    if orig_tokens.is_empty() {
        let last = word_count - 1;
        owners.extend((0..new_tokens.len()).map(|index| index.min(last)));
    } else {
        let mut prefix = 0;
        while prefix < orig_tokens.len()
            && prefix < new_tokens.len()
            && !orig_tokens[prefix].2
            && orig_tokens[prefix].0 == new_tokens[prefix]
        {
            prefix += 1;
        }
        let max_suffix = (orig_tokens.len() - prefix).min(new_tokens.len() - prefix);
        let mut suffix = 0;
        while suffix < max_suffix
            && !orig_tokens[orig_tokens.len() - 1 - suffix].2
            && orig_tokens[orig_tokens.len() - 1 - suffix].0
                == new_tokens[new_tokens.len() - 1 - suffix]
        {
            suffix += 1;
        }

        owners.extend(orig_tokens[..prefix].iter().map(|(_, owner, _)| *owner));

        let orig_mid = &orig_tokens[prefix..orig_tokens.len() - suffix];
        let new_mid = &new_tokens[prefix..new_tokens.len() - suffix];
        let left_boundary = (prefix > 0).then(|| orig_tokens[prefix - 1].1);
        let right_boundary = (suffix > 0).then(|| orig_tokens[orig_tokens.len() - suffix].1);

        if !new_mid.is_empty() {
            if !orig_mid.is_empty() && orig_mid.len().saturating_mul(new_mid.len()) <= 250_000 {
                let anchors =
                    filter_ghost_anchors(orig_mid, new_mid.len(), lcs_anchors(orig_mid, new_mid));
                let mut o_cursor = 0;
                let mut n_cursor = 0;
                for (oi, ni) in anchors {
                    let left = if o_cursor > 0 {
                        Some(orig_mid[o_cursor - 1].1)
                    } else {
                        left_boundary
                    };
                    assign_gap(
                        &orig_mid[o_cursor..oi],
                        ni - n_cursor,
                        left,
                        Some(orig_mid[oi].1),
                        &mut owners,
                    );
                    owners.push(orig_mid[oi].1);
                    o_cursor = oi + 1;
                    n_cursor = ni + 1;
                }
                let left = if o_cursor > 0 {
                    Some(orig_mid[o_cursor - 1].1)
                } else {
                    left_boundary
                };
                assign_gap(
                    &orig_mid[o_cursor..],
                    new_mid.len() - n_cursor,
                    left,
                    right_boundary,
                    &mut owners,
                );
            } else {
                assign_gap(
                    orig_mid,
                    new_mid.len(),
                    left_boundary,
                    right_boundary,
                    &mut owners,
                );
            }
        }

        owners.extend(
            orig_tokens[orig_tokens.len() - suffix..]
                .iter()
                .map(|(_, owner, _)| *owner),
        );
    }

    owners
}

pub fn split_source_words_match(actual: &[SplitSourceWord], expected: &[SplitSourceWord]) -> bool {
    actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(actual, expected)| {
            actual.id == expected.id
                && actual.start_ms == expected.start_ms
                && actual.end_ms == expected.end_ms
                && actual.channel == expected.channel
                && normalize_whitespace(&actual.text) == normalize_whitespace(&expected.text)
        })
}

struct ProjectedSegmentState {
    words: Vec<SplitSourceWord>,
    alignment_baseline: std::collections::HashMap<String, String>,
}

struct ValidatedSplitSource {
    rendered: Option<Vec<RenderedTranscriptSegment>>,
    alignment_baseline: std::collections::HashMap<String, String>,
}

fn advance_alignment_baseline(
    baseline: &mut std::collections::HashMap<String, String>,
    words: &[SplitSourceWord],
) {
    for word in words {
        let normalized = normalize_whitespace(&word.text);
        if !normalized.is_empty() {
            baseline.insert(word.id.clone(), normalized);
        }
    }
}

fn project_segment_text_states(
    words: &[SplitSourceWord],
    pending_save_texts: &[String],
    alignment_baseline: &std::collections::HashMap<String, String>,
) -> Vec<ProjectedSegmentState> {
    let mut projected: Vec<Word> = words
        .iter()
        .map(|word| Word {
            id: word.id.clone(),
            text: word.text.clone(),
            start_ms: word.start_ms,
            end_ms: word.end_ms,
            channel: word.channel,
            extra: Default::default(),
        })
        .collect();
    let ids: Vec<String> = words.iter().map(|word| word.id.clone()).collect();
    let mut baseline = alignment_baseline.clone();
    let mut states = Vec::with_capacity(pending_save_texts.len());
    for pending_text in pending_save_texts {
        let next = segment_text(&mut projected, &ids, pending_text, &baseline);
        advance_alignment_baseline(&mut baseline, &next);
        states.push(ProjectedSegmentState {
            words: next,
            alignment_baseline: baseline.clone(),
        });
    }
    states
}

pub fn project_segment_text_sources(
    words: &[SplitSourceWord],
    pending_save_texts: &[String],
    alignment_baseline: &std::collections::HashMap<String, String>,
) -> Vec<Vec<SplitSourceWord>> {
    project_segment_text_states(words, pending_save_texts, alignment_baseline)
        .into_iter()
        .map(|state| state.words)
        .collect()
}

fn words_match_source(selected: &[&Word], expected: &[SplitSourceWord]) -> bool {
    selected.len() == expected.len()
        && selected.iter().zip(expected).all(|(actual, expected)| {
            actual.id == expected.id
                && actual.start_ms == expected.start_ms
                && actual.end_ms == expected.end_ms
                && actual.channel == expected.channel
                && normalize_whitespace(&actual.text) == normalize_whitespace(&expected.text)
        })
}

fn render_snapshot_segments(
    snapshot: &Transcript,
    placeholder_word_id: Option<&str>,
) -> Result<Vec<RenderedTranscriptSegment>> {
    let mut input = snapshot.render_input()?;
    if let Some(word_id) = placeholder_word_id
        && let Some(word) = input.words.iter_mut().find(|word| word.id == word_id)
    {
        word.text = "_".into();
    }
    Ok(anlg_transcript::render_transcript_segments(
        RenderTranscriptRequest {
            transcripts: vec![input],
            speaker_context: None,
            preview: None,
            participant_human_ids: Vec::new(),
            self_human_id: None,
            humans: Vec::new(),
        },
    ))
}

fn validate_split_source(
    snapshot: &Transcript,
    selected_words: &[&Word],
    expected: &SplitExpectedSource,
) -> Result<ValidatedSplitSource> {
    if expected.words.is_empty() {
        return Err(ServiceError::Conflict);
    }
    let matched_baseline = if expected.pending_save_texts.is_empty() {
        words_match_source(selected_words, &expected.words)
            .then(|| expected.alignment_baseline.clone())
    } else {
        project_segment_text_states(
            &expected.words,
            &expected.pending_save_texts,
            &expected.alignment_baseline,
        )
        .into_iter()
        .rev()
        .find(|projected| words_match_source(selected_words, &projected.words))
        .map(|projected| projected.alignment_baseline)
        .or_else(|| {
            words_match_source(selected_words, &expected.words)
                .then(|| expected.alignment_baseline.clone())
        })
    };
    let Some(alignment_baseline) = matched_baseline else {
        return Err(ServiceError::Conflict);
    };
    if let Some(expected_key) = &expected.segment_key {
        let placeholder = selected_words
            .iter()
            .all(|word| word.text.trim().is_empty())
            .then(|| selected_words.first().map(|word| word.id.as_str()))
            .flatten();
        let rendered = render_snapshot_segments(snapshot, placeholder)?;
        let intact = rendered.iter().any(|segment| {
            &segment.key == expected_key
                && segment.words.len() == expected.words.len()
                && segment
                    .words
                    .iter()
                    .zip(&expected.words)
                    .all(|(word, expected)| word.id.as_deref() == Some(expected.id.as_str()))
        });
        if !intact {
            return Err(ServiceError::Conflict);
        }
        return Ok(ValidatedSplitSource {
            rendered: placeholder.is_none().then_some(rendered),
            alignment_baseline,
        });
    }
    Ok(ValidatedSplitSource {
        rendered: None,
        alignment_baseline,
    })
}

fn split_segment_speaker(
    snapshot: &mut Transcript,
    word_ids: &[String],
    text: &str,
    range: std::ops::Range<usize>,
    human_id: &str,
    expected_source: Option<&SplitExpectedSource>,
) -> Result<Option<usize>> {
    if range.start > range.end
        || range.end > text.len()
        || !text.is_char_boundary(range.start)
        || !text.is_char_boundary(range.end)
        || text[range.clone()].trim().is_empty()
    {
        return Err(ServiceError::Conflict);
    }
    let mut ordered_indices: Vec<usize> = (0..snapshot.words.len()).collect();
    ordered_indices.sort_by_key(|&index| snapshot.words[index].start_ms);
    let mut next_start_by_index: Vec<Option<i64>> = vec![None; snapshot.words.len()];
    for pair in ordered_indices.windows(2) {
        next_start_by_index[pair[0]] = Some(snapshot.words[pair[1]].start_ms);
    }

    let selected_ids: std::collections::HashSet<&str> =
        word_ids.iter().map(String::as_str).collect();
    let selected: Vec<usize> = ordered_indices
        .iter()
        .copied()
        .filter(|&index| selected_ids.contains(snapshot.words[index].id.as_str()))
        .collect();
    let tokens = token_spans(text);
    if selected.is_empty() || tokens.is_empty() {
        return Err(ServiceError::Conflict);
    }
    let selected_words: Vec<&Word> = selected
        .iter()
        .map(|&index| &snapshot.words[index])
        .collect();
    let (rendered, alignment_baseline) = match expected_source {
        Some(expected) => {
            let validated = validate_split_source(snapshot, &selected_words, expected)?;
            let rendered = match validated.rendered {
                Some(rendered) => rendered,
                None => render_snapshot_segments(snapshot, None)?,
            };
            (rendered, validated.alignment_baseline)
        }
        None => (
            render_snapshot_segments(snapshot, None)?,
            std::collections::HashMap::new(),
        ),
    };
    let word_spans = align_words_to_text_spans(&selected_words, text, &tokens, &alignment_baseline);

    let already_same_speaker = selected.iter().all(|&index| {
        let word_id = snapshot.words[index].id.as_str();
        rendered.iter().any(|segment| {
            segment.key.speaker_human_id.as_deref() == Some(human_id)
                && segment
                    .words
                    .iter()
                    .any(|word| word.id.as_deref() == Some(word_id))
        })
    });
    if already_same_speaker {
        let mut mutated = false;
        for (position, &word_index) in selected.iter().enumerate() {
            let next = word_spans[position]
                .clone()
                .map_or_else(String::new, |span| normalize_whitespace(&text[span]));
            if normalize_whitespace(&snapshot.words[word_index].text) != next {
                snapshot.words[word_index].text = next;
                mutated = true;
            }
        }
        return Ok(mutated.then_some(0));
    }

    let mut replacements: std::collections::HashMap<String, Vec<Word>> =
        std::collections::HashMap::with_capacity(selected.len());
    let mut cloned_from: Vec<(String, Vec<String>)> = Vec::new();
    let mut target_word_ids: Vec<String> = Vec::new();

    for (position, &word_index) in selected.iter().enumerate() {
        let word = &snapshot.words[word_index];
        let Some(span) = word_spans[position].clone() else {
            replacements.insert(
                word.id.clone(),
                vec![Word {
                    text: String::new(),
                    ..word.clone()
                }],
            );
            continue;
        };
        let word_start = span.start;
        let word_end = span.end;
        let sel_start = range.start.clamp(word_start, word_end);
        let sel_end = range.end.clamp(word_start, word_end);
        let before = normalize_whitespace(&text[word_start..sel_start]);
        let target = normalize_whitespace(&text[sel_start..sel_end]);
        let after = normalize_whitespace(&text[sel_end..word_end]);
        let split_ceiling = next_start_by_index[word_index].map_or_else(
            || word.end_ms.max(word.start_ms),
            |next| word.end_ms.min(next).max(word.start_ms),
        );
        let split_at = |offset: usize| {
            interpolate_ms(word.start_ms, word.end_ms, word_start, word_end, offset)
                .min(split_ceiling)
        };

        let pieces: Vec<(bool, i64, i64, String)> =
            match (!before.is_empty(), !target.is_empty(), !after.is_empty()) {
                (true, true, true) => {
                    let (t1, t2) = three_way_split_times(
                        word.start_ms,
                        word.end_ms,
                        split_ceiling,
                        word_start,
                        word_end,
                        sel_start,
                        sel_end,
                    );
                    vec![
                        (false, word.start_ms, t1, before),
                        (true, t1, t2, target),
                        (false, t2, word.end_ms, after),
                    ]
                }
                (true, true, false) => {
                    let t = split_at(sel_start);
                    vec![
                        (false, word.start_ms, t, before),
                        (true, t, word.end_ms, target),
                    ]
                }
                (false, true, true) => {
                    let t = split_at(sel_end);
                    vec![
                        (true, word.start_ms, t, target),
                        (false, t, word.end_ms, after),
                    ]
                }
                (false, true, false) => vec![(true, word.start_ms, word.end_ms, target)],
                _ => vec![(
                    false,
                    word.start_ms,
                    word.end_ms,
                    normalize_whitespace(&text[word_start..word_end]),
                )],
            };

        let mut next_words = Vec::with_capacity(pieces.len());
        let mut added_ids = Vec::new();
        for (piece_index, (is_target, start_ms, end_ms, piece_text)) in
            pieces.into_iter().enumerate()
        {
            let id = if piece_index == 0 {
                word.id.clone()
            } else {
                let id = uuid::Uuid::new_v4().to_string();
                added_ids.push(id.clone());
                id
            };
            if is_target && !piece_text.is_empty() {
                target_word_ids.push(id.clone());
            }
            next_words.push(Word {
                id,
                text: piece_text,
                start_ms,
                end_ms,
                ..word.clone()
            });
        }
        if !added_ids.is_empty() {
            cloned_from.push((word.id.clone(), added_ids));
        }
        replacements.insert(word.id.clone(), next_words);
    }

    if target_word_ids.is_empty() {
        return Err(ServiceError::Conflict);
    }

    let mut original_words: Vec<Option<Word>> = std::mem::take(&mut snapshot.words)
        .into_iter()
        .map(Some)
        .collect();
    let mut next_snapshot_words = Vec::with_capacity(original_words.len() + cloned_from.len() * 2);
    for index in ordered_indices {
        let Some(word) = original_words[index].take() else {
            continue;
        };
        if let Some(replaced) = replacements.remove(&word.id) {
            next_snapshot_words.extend(replaced);
        } else {
            next_snapshot_words.push(word);
        }
    }
    snapshot.words = next_snapshot_words;
    propagate_split_word_hints(&mut snapshot.hints, &cloned_from);

    let assigned = target_word_ids.len();
    apply_assignment(
        snapshot,
        &SpeakerAssignment {
            transcript_id: snapshot.id.clone(),
            anchor: target_word_ids[0].clone(),
            human_id: human_id.to_owned(),
            scope: SpeakerScope::Segment {
                word_ids: target_word_ids,
            },
        },
        None,
        &super::speaker::SelfIdentity::default(),
        true,
    )?;
    Ok(Some(assigned))
}

enum SegmentHintTrim {
    NotSegment(Value),
    Retained(Value),
    Removed,
}

fn trim_segment_assignment_hint(
    mut hint: Value,
    removed: &std::collections::HashSet<&str>,
    reserved_id: Option<&str>,
    used_ids: &mut std::collections::HashSet<String>,
) -> SegmentHintTrim {
    let hint_type = match hint["type"].as_str() {
        Some("automatic_speaker_assignment") => "automatic_speaker_assignment",
        Some("user_speaker_assignment") => "user_speaker_assignment",
        _ => return SegmentHintTrim::NotSegment(hint),
    };
    let Ok(mut existing) = super::model::hint_value(&hint) else {
        return SegmentHintTrim::NotSegment(hint);
    };
    let Some(ids) = segment_ids(&mut existing) else {
        return SegmentHintTrim::NotSegment(hint);
    };
    let remaining: Vec<String> = ids
        .iter()
        .filter_map(Value::as_str)
        .filter(|word_id| !removed.contains(word_id))
        .map(str::to_owned)
        .collect();
    if remaining.is_empty() {
        return SegmentHintTrim::Removed;
    }
    let anchor_removed = hint["word_id"]
        .as_str()
        .is_some_and(|word_id| removed.contains(word_id));
    let id_collides = reserved_id.is_some_and(|id| hint["id"].as_str() == Some(id));
    if remaining.len() != ids.len() {
        *ids = remaining.iter().cloned().map(Value::String).collect();
        hint["value"] = Value::String(existing.to_string());
    }
    if anchor_removed || id_collides {
        let next_anchor = remaining[0].clone();
        let mut next_id = format!("{next_anchor}:{hint_type}:segment");
        let mut n = 1usize;
        while !used_ids.insert(next_id.clone()) {
            next_id = format!("{next_anchor}:{hint_type}:segment:{n}");
            n += 1;
        }
        hint["id"] = json!(next_id);
        hint["word_id"] = json!(next_anchor);
    }
    SegmentHintTrim::Retained(hint)
}

pub(super) fn remove_word_hints<'a>(
    hints: &mut Vec<Value>,
    removed: &HashSet<&str>,
    words: impl Iterator<Item = (&'a str, i64, Option<i64>)>,
) -> Result<()> {
    if removed.is_empty() {
        return Ok(());
    }
    let mut used_ids = hints
        .iter()
        .filter_map(|hint| hint["id"].as_str().map(str::to_owned))
        .collect();
    let providers: HashMap<_, _> = hints
        .iter()
        .filter(|hint| hint["type"] == "provider_speaker_index")
        .filter_map(|hint| Some((hint["word_id"].as_str()?, hint)))
        .collect();
    let mut speakers = HashMap::new();
    let mut anchors = HashMap::new();
    let mut fallback = None;
    for (id, mut channel, mut index) in words {
        if let Some(hint) = providers.get(id) {
            let value = super::model::hint_value(hint)?;
            channel = value["channel"].as_i64().unwrap_or(channel);
            index = value["speaker_index"].as_i64();
        }
        if removed.contains(id) {
            speakers.insert(id, (channel, index));
        } else {
            fallback.get_or_insert(id);
            anchors.entry((channel, index)).or_insert(id);
            anchors.entry((channel, None)).or_insert(id);
        }
    }
    for hint in std::mem::take(hints) {
        let mut hint = match trim_segment_assignment_hint(hint, removed, None, &mut used_ids) {
            SegmentHintTrim::Removed => continue,
            SegmentHintTrim::Retained(hint) | SegmentHintTrim::NotSegment(hint) => hint,
        };
        let Some(&(channel, index)) = hint["word_id"].as_str().and_then(|id| speakers.get(id))
        else {
            hints.push(hint);
            continue;
        };
        match hint["type"].as_str() {
            Some("provider_speaker_index") => continue,
            Some("automatic_speaker_assignment" | "user_speaker_assignment") => {
                let mut value = super::model::hint_value(&hint)?;
                if !value.is_object() || value["scope"] == "segment" {
                    return Err(failure(
                        "Malformed speaker assignment; original data preserved.",
                    ));
                }
                let (channel, index) = super::model::explicit_speaker(&value)
                    .unwrap_or((channel, value["speaker_index"].as_i64().or(index)));
                if !value["scope"].is_object() {
                    value["scope"] = json!("speaker");
                    value["channel"] = json!(channel);
                    value["speaker_index"] = json!(index);
                    hint["value"] = Value::String(value.to_string());
                }
                hint["word_id"] = json!(anchors.get(&(channel, index)).copied().or(fallback));
            }
            _ => {}
        }
        hints.push(hint);
    }
    Ok(())
}

fn unify_speaker_index(snapshot: &mut Transcript, word_ids: &[String], speaker_index: i32) {
    let selected: std::collections::HashSet<&str> = word_ids.iter().map(String::as_str).collect();
    let mut used_ids: std::collections::HashSet<String> = snapshot
        .hints
        .iter()
        .filter_map(|hint| hint["id"].as_str().map(str::to_owned))
        .collect();
    let mut renumbered = std::collections::HashSet::new();
    let mut hints = Vec::with_capacity(snapshot.hints.len() + word_ids.len());
    for mut hint in std::mem::take(&mut snapshot.hints) {
        if hint["type"].as_str() == Some("provider_speaker_index")
            && let Some(word_id) = hint["word_id"]
                .as_str()
                .filter(|id| selected.contains(id))
                .map(str::to_owned)
        {
            let value = super::model::hint_value(&hint).unwrap_or_default();
            let channel = value["channel"].as_i64().map_or_else(
                || {
                    snapshot
                        .words
                        .iter()
                        .find(|word| word.id == word_id)
                        .map_or(0, |word| word.channel)
                },
                |channel| channel as i32,
            );
            hint["value"] = json!({"channel": channel, "speaker_index": speaker_index})
                .to_string()
                .into();
            renumbered.insert(word_id);
            hints.push(hint);
            continue;
        }
        match trim_segment_assignment_hint(hint, &selected, None, &mut used_ids) {
            SegmentHintTrim::Retained(hint) | SegmentHintTrim::NotSegment(hint) => {
                hints.push(hint);
            }
            SegmentHintTrim::Removed => {}
        }
    }
    for word in &snapshot.words {
        if selected.contains(word.id.as_str()) && !renumbered.contains(&word.id) {
            hints.push(json!({
                "id": format!("{}:provider_speaker_index", word.id),
                "word_id": word.id,
                "type": "provider_speaker_index",
                "value": json!({"channel": word.channel, "speaker_index": speaker_index}).to_string(),
            }));
        }
    }
    snapshot.hints = hints;
}

fn provisional_identity(segment: &RenderedTranscriptSegment) -> Option<Option<&str>> {
    segment
        .provisional_speaker
        .as_ref()
        .map(|provisional| provisional.human_id.as_deref())
        .filter(|human_id| human_id.is_some() || !super::speaker::owns_microphone(segment))
}

fn resolved_speaker_target<'a>(
    rendered: &'a [RenderedTranscriptSegment],
    anchor: &str,
    fallback_key: &'a anlg_transcript::SegmentKey,
    fallback_label: &'a str,
) -> (
    &'a anlg_transcript::SegmentKey,
    &'a str,
    Option<Option<&'a str>>,
) {
    rendered
        .iter()
        .find(|segment| {
            segment
                .words
                .iter()
                .any(|word| word.id.as_deref() == Some(anchor))
        })
        .map(|segment| {
            (
                &segment.key,
                segment.speaker_label.as_str(),
                provisional_identity(segment),
            )
        })
        .unwrap_or((fallback_key, fallback_label, None))
}

fn matching_speaker_word_ids(
    rendered: &[RenderedTranscriptSegment],
    transcript_words: &std::collections::HashSet<&str>,
    target_key: &anlg_transcript::SegmentKey,
    target_label: &str,
    target_provisional: Option<Option<&str>>,
) -> Vec<String> {
    let mut word_ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for segment in rendered {
        if &segment.key != target_key
            || segment.speaker_label != target_label
            || provisional_identity(segment) != target_provisional
        {
            continue;
        }
        for word in &segment.words {
            let Some(id) = word.id.as_deref() else {
                continue;
            };
            if transcript_words.contains(id) && seen.insert(id) {
                word_ids.push(id.to_owned());
            }
        }
    }
    word_ids
}

fn can_expand_unnumbered_across_transcripts(
    target_key: &anlg_transcript::SegmentKey,
    source_self_override: &super::speaker::TranscriptSelfOverride,
    source_default_direct_mic_self: bool,
    target_self_override: &super::speaker::TranscriptSelfOverride,
    target_default_direct_mic_self: bool,
) -> bool {
    if target_key.speaker_human_id.is_some() {
        return true;
    }
    if target_key.channel != anlg_transcript::ChannelProfile::DirectMic {
        return false;
    }
    if !source_default_direct_mic_self || !target_default_direct_mic_self {
        return false;
    }
    !matches!(
        source_self_override,
        super::speaker::TranscriptSelfOverride::Anonymous
    ) && !matches!(
        target_self_override,
        super::speaker::TranscriptSelfOverride::Anonymous
    )
}

pub(crate) fn same_speaker_word_ids_in_transcript(
    rendered: &[RenderedTranscriptSegment],
    transcript_words: &std::collections::HashSet<&str>,
    anchor: &str,
    fallback_key: &anlg_transcript::SegmentKey,
    fallback_label: &str,
) -> Vec<String> {
    let (target_key, target_label, target_provisional) =
        resolved_speaker_target(rendered, anchor, fallback_key, fallback_label);
    matching_speaker_word_ids(
        rendered,
        transcript_words,
        target_key,
        target_label,
        target_provisional,
    )
}

async fn load_transcript_render_context(
    services: &Services,
    transcript_id: &str,
) -> Result<(
    Option<anlg_transcript::SpeakerContext>,
    super::speaker::SelfIdentity,
    bool,
)> {
    let rows = services
        .executor
        .execute(
            "SELECT t.source, t.metadata_json AS transcript_metadata_json, s.metadata_json AS session_metadata_json FROM transcripts t JOIN sessions s ON s.id = t.session_id WHERE t.id = ? AND t.deleted_at IS NULL AND s.deleted_at IS NULL LIMIT 1".into(),
            vec![json!(transcript_id)],
        )
        .await
        .map_err(failure)?;
    let Some(row) = rows.first() else {
        let self_identity = super::speaker::load_self_identity(services).await?;
        return Ok((None, self_identity, true));
    };
    let speaker_context =
        super::speaker::parse_speaker_context(row["session_metadata_json"].as_str());
    let self_identity = super::speaker::load_transcript_self_identity(
        services,
        row["transcript_metadata_json"].as_str(),
    )
    .await?;
    let default_direct_mic_self = !super::speaker::is_imported_source(row["source"].as_str());
    Ok((speaker_context, self_identity, default_direct_mic_self))
}

fn apply_assignment(
    snapshot: &mut Transcript,
    assignment: &SpeakerAssignment,
    speaker_context: Option<anlg_transcript::SpeakerContext>,
    self_identity: &super::speaker::SelfIdentity,
    default_direct_mic_self: bool,
) -> Result<()> {
    let snapshot_words: std::collections::HashSet<&str> =
        snapshot.words.iter().map(|word| word.id.as_str()).collect();
    if !snapshot_words.contains(assignment.anchor.as_str()) {
        return Err(ServiceError::Conflict);
    }
    let value = match &assignment.scope {
        SpeakerScope::All {
            channel,
            speaker_index,
        } => json!({
            "human_id": assignment.human_id, "scope": "speaker", "channel": channel, "speaker_index": speaker_index,
        }),
        SpeakerScope::Segment { word_ids } => {
            if !word_ids.iter().any(|id| id == &assignment.anchor)
                || word_ids
                    .iter()
                    .any(|id| !snapshot_words.contains(id.as_str()))
            {
                return Err(ServiceError::Conflict);
            }
            json!({"human_id": assignment.human_id, "scope": "segment", "word_ids": word_ids, "extend_to_adjacent": false})
        }
        SpeakerScope::AllUnnumbered { key, speaker_label } => {
            let rendered = super::speaker::render_transcript_segments(
                RenderTranscriptRequest {
                    transcripts: vec![snapshot.render_input()?],
                    speaker_context,
                    preview: None,
                    participant_human_ids: Vec::new(),
                    self_human_id: self_identity.human_id.clone(),
                    humans: self_identity.render_human().into_iter().collect(),
                },
                default_direct_mic_self,
            );
            let word_ids = same_speaker_word_ids_in_transcript(
                &rendered,
                &snapshot_words,
                &assignment.anchor,
                key,
                speaker_label,
            );
            if !word_ids.iter().any(|id| id == &assignment.anchor)
                || word_ids
                    .iter()
                    .any(|id| !snapshot_words.contains(id.as_str()))
            {
                return Err(ServiceError::Conflict);
            }
            json!({"human_id": assignment.human_id, "scope": "segment", "word_ids": word_ids, "extend_to_adjacent": false})
        }
    };
    let is_segment = !matches!(assignment.scope, SpeakerScope::All { .. });
    let suffix = if is_segment { ":segment" } else { "" };
    let id = format!("{}:user_speaker_assignment{suffix}", assignment.anchor);
    if is_segment {
        let assigned: std::collections::HashSet<&str> = value["word_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut updated_hints = Vec::with_capacity(snapshot.hints.len() + 1);
        let mut used_ids: std::collections::HashSet<String> = snapshot
            .hints
            .iter()
            .filter_map(|hint| hint["id"].as_str().map(str::to_owned))
            .collect();
        used_ids.insert(id.clone());
        for hint in std::mem::take(&mut snapshot.hints) {
            match trim_segment_assignment_hint(hint, &assigned, Some(&id), &mut used_ids) {
                SegmentHintTrim::Retained(hint) => updated_hints.push(hint),
                SegmentHintTrim::Removed => {}
                SegmentHintTrim::NotSegment(hint) => {
                    if hint["id"] != id {
                        updated_hints.push(hint);
                    }
                }
            }
        }
        snapshot.hints = updated_hints;
    } else {
        snapshot.hints.retain(|hint| hint["id"] != id);
        release_renamed_voice(snapshot, assignment);
    }
    snapshot.hints.push(json!({"id": id, "word_id": assignment.anchor, "type": "user_speaker_assignment", "value": value.to_string()}));
    Ok(())
}

fn release_renamed_voice(snapshot: &mut Transcript, assignment: &SpeakerAssignment) {
    let SpeakerScope::All {
        channel,
        speaker_index,
    } = assignment.scope
    else {
        return;
    };
    let mut shown: HashMap<String, String> = HashMap::new();
    for kind in ["automatic_speaker_assignment", "user_speaker_assignment"] {
        for hint in snapshot.hints.iter().filter(|hint| hint["type"] == kind) {
            let Ok(mut value) = super::model::hint_value(hint) else {
                continue;
            };
            let Some(human) = value["human_id"].as_str().map(str::to_owned) else {
                continue;
            };
            for id in segment_ids(&mut value).into_iter().flatten() {
                if let Some(id) = id.as_str() {
                    shown.insert(id.to_owned(), human.clone());
                }
            }
        }
    }
    let Some(renamed) = shown.get(&assignment.anchor) else {
        return;
    };
    let speakers: HashMap<String, Option<i64>> = snapshot
        .hints
        .iter()
        .filter(|hint| hint["type"] == "provider_speaker_index")
        .filter_map(|hint| {
            let value = super::model::hint_value(hint).ok()?;
            Some((
                hint["word_id"].as_str()?.to_owned(),
                value["speaker_index"].as_i64(),
            ))
        })
        .collect();
    let channel = anlg_transcript::ChannelProfile::from(channel);
    let released: HashSet<&str> = snapshot
        .words
        .iter()
        .filter(|word| {
            anlg_transcript::ChannelProfile::from(word.channel) == channel
                && speakers.get(&word.id).copied().flatten() == Some(i64::from(speaker_index))
                && shown.get(&word.id) == Some(renamed)
        })
        .map(|word| word.id.as_str())
        .collect();
    let mut used_ids = snapshot
        .hints
        .iter()
        .filter_map(|hint| hint["id"].as_str().map(str::to_owned))
        .collect();
    snapshot.hints = std::mem::take(&mut snapshot.hints)
        .into_iter()
        .filter_map(|hint| {
            match trim_segment_assignment_hint(hint, &released, None, &mut used_ids) {
                SegmentHintTrim::Retained(hint) | SegmentHintTrim::NotSegment(hint) => Some(hint),
                SegmentHintTrim::Removed => None,
            }
        })
        .collect();
}

pub(super) async fn journal(
    services: &Services,
    id: &str,
    operation: &str,
    delta: &LiveTranscriptDelta,
) -> Result<()> {
    let encoded = serde_json::to_string(delta).map_err(failure)?;
    let previous = services
        .executor
        .execute(
            "SELECT delta_json FROM transcript_live_deltas WHERE id = ? AND transcript_id = ?"
                .into(),
            vec![json!(operation), json!(id)],
        )
        .await
        .map_err(failure)?;
    if let Some(row) = previous.first() {
        return if string(row, "delta_json")? == encoded {
            Ok(())
        } else {
            Err(ServiceError::Conflict)
        };
    }
    services.executor.execute_transaction(vec![
        statement("INSERT OR IGNORE INTO transcript_live_state (transcript_id) SELECT t.id FROM transcripts t JOIN sessions s ON s.id = t.session_id WHERE t.id = ? AND t.deleted_at IS NULL AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?)))", vec![json!(id), super::access::param()], None),
        statement("INSERT INTO transcript_live_deltas (id, transcript_id, sequence, delta_json) SELECT ?, l.transcript_id, l.next_sequence, ? FROM transcript_live_state l JOIN transcripts t ON t.id = l.transcript_id JOIN sessions s ON s.id = t.session_id WHERE l.transcript_id = ? AND t.deleted_at IS NULL AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?)))", vec![json!(operation), json!(encoded), json!(id), super::access::param()], Some(1)),
        statement("UPDATE transcript_live_state SET next_sequence = next_sequence + 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE transcript_id = ?", vec![json!(id)], Some(1)),
    ]).await.map_err(failure)?;
    Ok(())
}

pub(super) async fn load(services: &Services, id: Arc<str>) -> Result<Transcript> {
    load_snapshot(services, id, true).await
}

async fn load_snapshot(services: &Services, id: Arc<str>, replay: bool) -> Result<Transcript> {
    let rows = services.executor.execute(
        "SELECT t.started_at_ms, t.content_revision, t.words_json, t.speaker_hints_json, COALESCE(l.next_sequence, 0) AS next_sequence FROM transcripts t LEFT JOIN transcript_live_state l ON l.transcript_id = t.id JOIN sessions s ON s.id = t.session_id WHERE t.id = ? AND t.deleted_at IS NULL AND s.deleted_at IS NULL AND (s.locked = 0 OR s.id IN (SELECT value FROM json_each(?)))".into(),
        vec![json!(id), super::access::param()],
    ).await.map_err(failure)?;
    let row = rows.first().ok_or(ServiceError::Conflict)?;
    let words = string(row, "words_json")?;
    let hints = string(row, "speaker_hints_json")?;
    if words.len() + hints.len() > MAX_SNAPSHOT_BYTES {
        return Err(ServiceError::Unsupported(
            "Transcript exceeds the bounded snapshot limit; original preserved.".into(),
        ));
    }
    let mut transcript = Transcript {
        id: id.clone(),
        started_at: integer(row, "started_at_ms")?,
        revision: integer(row, "content_revision")?,
        sequence: integer(row, "next_sequence")?,
        words: serde_json::from_str(words).map_err(failure)?,
        hints: serde_json::from_str(hints).map_err(failure)?,
    };
    for word in &transcript.words {
        word.validate()?;
    }
    if !replay {
        return Ok(transcript);
    }
    let mut sequence = -1;
    loop {
        let rows = services.executor.execute(
            "SELECT sequence, delta_json FROM transcript_live_deltas WHERE transcript_id = ? AND sequence > ? AND sequence < ? ORDER BY sequence LIMIT 64".into(),
            vec![json!(id), json!(sequence), json!(transcript.sequence)],
        ).await.map_err(failure)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let raw = string(&row, "delta_json")?;
            if raw.len() > MAX_SNAPSHOT_BYTES {
                return Err(failure("Oversized live journal entry."));
            }
            transcript.apply(&serde_json::from_str(raw).map_err(failure)?)?;
            sequence = integer(&row, "sequence")?;
        }
    }
    Ok(transcript)
}

pub(super) async fn save(services: &Services, snapshot: Transcript) -> Result<()> {
    services
        .executor
        .execute_transaction(save_statements(&snapshot)?)
        .await
        .map_err(|error| match error {
            anlg_db_execute::Error::UnexpectedRowsAffected { .. } => ServiceError::Conflict,
            error => failure(error),
        })?;
    Ok(())
}

fn save_statements(snapshot: &Transcript) -> Result<Vec<TransactionStatement>> {
    let words = serde_json::to_string(&snapshot.words).map_err(failure)?;
    let hints = serde_json::to_string(&snapshot.hints).map_err(failure)?;
    if words.len() + hints.len() > MAX_SNAPSHOT_BYTES {
        return Err(failure(
            "Transcript snapshot limit exceeded; journal preserved.",
        ));
    }
    Ok(vec![
        statement(
            "UPDATE transcripts SET words_json = ?, speaker_hints_json = ?, content_revision = content_revision + 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ? AND content_revision = ? AND deleted_at IS NULL AND COALESCE((SELECT next_sequence FROM transcript_live_state WHERE transcript_id = transcripts.id), 0) = ? AND EXISTS (SELECT 1 FROM sessions WHERE id = transcripts.session_id AND deleted_at IS NULL AND (locked = 0 OR id IN (SELECT value FROM json_each(?))))",
            vec![
                json!(words),
                json!(hints),
                json!(snapshot.id),
                json!(snapshot.revision),
                json!(snapshot.sequence),
                super::access::param(),
            ],
            Some(1),
        ),
        statement(
            "DELETE FROM transcript_live_state WHERE transcript_id = ?",
            vec![json!(snapshot.id)],
            None,
        ),
    ])
}

pub fn statement(
    sql: &str,
    params: Vec<Value>,
    expected_rows_affected: Option<u64>,
) -> TransactionStatement {
    TransactionStatement {
        sql: sql.into(),
        params,
        expected_rows_affected,
    }
}

pub fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| failure(format!("Invalid {key}; original record preserved.")))
}

pub fn integer(value: &Value, key: &str) -> Result<i64> {
    value[key]
        .as_i64()
        .ok_or_else(|| failure(format!("Invalid {key}; original record preserved.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renaming_a_voice_replaces_exactly_the_name_shown_on_it() {
        let word = |id: &str, start: i64, channel: i32| json!({"id": id, "text": id, "start_ms": start, "end_ms": start + 400, "channel": channel});
        let hint = |id: &str, word: &str, kind: &str, value: Value| json!({"id": id, "word_id": word, "type": kind, "value": value.to_string()});
        let turn = |human: &str, words: &[&str]| json!({"human_id": human, "scope": "segment", "word_ids": words});
        for (case, stored, picked) in [("hidden", 1, 1), ("damaged", 1, 1), ("many channels", 3, 2)]
        {
            let mut hints: Vec<Value> = ["a", "b", "c"]
                .iter()
                .map(|id| {
                    hint(
                        &format!("n{id}"),
                        id,
                        "provider_speaker_index",
                        json!({"channel": stored, "speaker_index": 0}),
                    )
                })
                .collect();
            if case == "hidden" {
                hints.push(hint(
                    "h0",
                    "a",
                    "automatic_speaker_assignment",
                    turn("dan", &["a"]),
                ));
                hints.push(hint(
                    "h1",
                    "a",
                    "user_speaker_assignment",
                    turn("ana", &["a", "c"]),
                ));
            }
            hints.push(hint(
                "h2",
                "a",
                "user_speaker_assignment",
                turn("ben", &["a", "b"]),
            ));
            if case == "damaged" {
                hints.push(hint("bad", "c", "user_speaker_assignment", json!({})));
            }
            let mut snapshot = Transcript {
                id: "t".into(),
                started_at: 0,
                revision: 0,
                sequence: 0,
                words: [
                    word("a", 0, stored),
                    word("b", 2000, stored),
                    word("c", 4000, stored),
                ]
                .map(|word| serde_json::from_value(word).unwrap())
                .into(),
                hints,
            };
            apply_assignment(
                &mut snapshot,
                &SpeakerAssignment {
                    transcript_id: "t".into(),
                    anchor: "a".into(),
                    human_id: "cleo".into(),
                    scope: SpeakerScope::All {
                        channel: picked,
                        speaker_index: 0,
                    },
                },
                None,
                &crate::meeting::speaker::SelfIdentity::default(),
                false,
            )
            .unwrap();
            assert_eq!(
                snapshot.hints.iter().any(|hint| hint["id"] == "bad"),
                case == "damaged"
            );
            snapshot.hints.retain(|hint| hint["id"] != "bad");
            let rendered = crate::meeting::speaker::render_transcript_segments(
                RenderTranscriptRequest {
                    transcripts: vec![snapshot.render_input().unwrap()],
                    speaker_context: None,
                    preview: None,
                    participant_human_ids: Vec::new(),
                    self_human_id: None,
                    humans: Vec::new(),
                },
                false,
            );
            let names: Vec<_> = rendered
                .iter()
                .flat_map(|segment| {
                    segment
                        .words
                        .iter()
                        .map(|_| segment.key.speaker_human_id.as_deref())
                })
                .collect();
            let last = if case == "hidden" { "ana" } else { "cleo" };
            assert_eq!(names, [Some("cleo"), Some("cleo"), Some(last)], "{case}");
        }
    }

    #[test]
    fn edited_segment_text_maps_tokens_onto_words_in_chronological_cue_order() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let mut words = vec![
            word("a", "Hello", 0, 0),
            word("b", " there", 0, 0),
            word("c", " friend", 0, 0),
            word("x", "kept", 0, 0),
        ];
        let empty = std::collections::HashMap::new();
        let ids = ["a", "b", "c"].map(String::from);
        segment_text(&mut words, &ids, "Hi there  my good friend", &empty);
        let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Hi", "there my good", "friend", "kept"]);
        segment_text(&mut words, &ids, "Bye", &empty);
        let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Bye", "", "", "kept"]);

        let mut cues = vec![
            word("c1", "Good morning", 1500, 2500),
            word("c0", "Hello there", 0, 1000),
        ];
        segment_text(
            &mut cues,
            &["c0".into(), "c1".into()],
            "Hi there Good morning",
            &empty,
        );
        assert_eq!(
            cues.iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("c1", "Good morning", 1500, 2500),
                ("c0", "Hi there", 0, 1000),
            ]
        );
    }

    #[test]
    fn merging_segments_renumbers_them_to_the_first_speaker_and_drops_their_assignments() {
        let word = |id: &str, start: i64| Word {
            id: id.into(),
            text: id.into(),
            start_ms: start,
            end_ms: start + 100,
            channel: 1,
            extra: Default::default(),
        };
        let speaker = |id: &str, index: i32| json!({"id": format!("{id}:provider_speaker_index"), "word_id": id, "type": "provider_speaker_index", "value": json!({"channel": 1, "speaker_index": index}).to_string()});
        let mut transcript = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![word("a", 0), word("b", 200), word("c", 400)],
            hints: vec![
                speaker("a", 0),
                speaker("b", 1),
                json!({"id": "b:user_speaker_assignment:segment", "word_id": "b", "type": "user_speaker_assignment", "value": json!({"human_id": "h", "scope": "segment", "word_ids": ["b"]}).to_string()}),
            ],
        };
        let speakers = |transcript: &Transcript| {
            anlg_transcript::render_transcript_segments(RenderTranscriptRequest {
                transcripts: vec![transcript.render_input().unwrap()],
                speaker_context: None,
                preview: None,
                participant_human_ids: Vec::new(),
                self_human_id: None,
                humans: Vec::new(),
            })
            .into_iter()
            .map(|segment| (segment.key.speaker_index, segment.key.speaker_human_id))
            .collect::<Vec<_>>()
        };
        assert_eq!(speakers(&transcript).len(), 3);
        unify_speaker_index(&mut transcript, &["a".into(), "b".into(), "c".into()], 0);
        assert_eq!(speakers(&transcript), [(Some(0), None)]);
    }

    #[tokio::test]
    async fn clear_soft_deletes_session_transcripts_and_requires_unlock() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title, locked) VALUES ('s1', 'Open', 0), ('s2', 'Locked', 1), ('s3', 'Other', 0), ('s4', 'Pending', 0)").await;
        sql("INSERT INTO transcripts (id, session_id, words_json) VALUES ('t1', 's1', '[]'), ('t2', 's2', '[]'), ('t3', 's3', '[]'), ('t4', 's4', '[]')").await;
        sql("INSERT INTO session_attachments (id, session_id, source_type, source_id) VALUES ('a1', 's1', 'session_audio', 'primary')").await;
        sql("INSERT INTO transcript_live_state (transcript_id, next_sequence) VALUES ('t1', 1), ('t4', 1)")
            .await;
        sql("INSERT INTO transcript_live_deltas (id, transcript_id, sequence, delta_json) VALUES ('d1', 't1', 0, '{}'), ('d4', 't4', 0, '{}')").await;
        sql("INSERT INTO app_settings (id, value_json) VALUES ('capture_lifecycle_pending:s4', '{\"transcriptId\":\"t4\"}')").await;

        let store = TranscriptStore(runtime.clone());
        let error = store.clear(SessionId("s2".into())).unwrap().receive().await;
        assert!(error.is_err());

        let pending_error = store
            .clear(SessionId("s4".into()))
            .unwrap()
            .receive()
            .await
            .unwrap_err();
        assert!(
            pending_error.to_string().contains("pending recording"),
            "{pending_error}"
        );
        assert_eq!(
            sql("SELECT id FROM transcripts WHERE id = 't4' AND deleted_at IS NULL")
                .await
                .len(),
            1
        );
        assert_eq!(
            sql("SELECT id FROM transcript_live_deltas WHERE id = 'd4'")
                .await
                .len(),
            1
        );

        store
            .clear(SessionId("s1".into()))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            sql("SELECT id FROM transcripts WHERE session_id = 's1' AND deleted_at IS NULL")
                .await
                .is_empty()
        );
        assert!(
            sql("SELECT id FROM transcript_live_deltas WHERE transcript_id = 't1'")
                .await
                .is_empty()
        );
        assert_eq!(
            sql("SELECT id FROM session_attachments WHERE id = 'a1' AND deleted_at IS NULL")
                .await
                .len(),
            1
        );
        assert_eq!(
            sql(
                "SELECT id FROM transcripts WHERE session_id IN ('s2', 's3', 's4') AND deleted_at IS NULL"
            )
            .await
            .len(),
            3
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn clear_preserves_queued_session_dirty_write_timestamp() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title, locked) VALUES ('s1', 'Initial', 0)").await;
        sql("INSERT INTO transcripts (id, session_id, words_json) VALUES ('t1', 's1', '[]')").await;
        sql("UPDATE sessions SET title = 'Renamed offline' WHERE id = 's1'").await;
        sql("UPDATE e2ee_dirty_rows SET dirtied_at_ms = 1700000000000 WHERE table_name = 'sessions' AND row_id = 's1'").await;
        let before = sql("SELECT generation, dirtied_at_ms FROM e2ee_dirty_rows WHERE table_name = 'sessions' AND row_id = 's1'").await;
        assert_eq!(before.len(), 1);
        assert_eq!(before[0]["dirtied_at_ms"].as_i64(), Some(1_700_000_000_000));

        TranscriptStore(runtime.clone())
            .clear(SessionId("s1".into()))
            .unwrap()
            .receive()
            .await
            .unwrap();

        let after = sql("SELECT generation, dirtied_at_ms FROM e2ee_dirty_rows WHERE table_name = 'sessions' AND row_id = 's1'").await;
        assert_eq!(after, before);
        assert!(
            sql("SELECT id FROM transcripts WHERE session_id = 's1' AND deleted_at IS NULL")
                .await
                .is_empty()
        );
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn merging_one_unnumbered_turn_into_numbered_speaker_preserves_other_turns() {
        let word = |id: &str, start: i64, channel: i32| Word {
            id: id.into(),
            text: id.into(),
            start_ms: start,
            end_ms: start + 100,
            channel,
            extra: Default::default(),
        };
        let mut transcript = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("numbered", 0, 0),
                word("turn1", 200, 0),
                word("remote", 400, 1),
                word("turn2", 600, 0),
            ],
            hints: vec![
                json!({
                    "id": "numbered:provider_speaker_index",
                    "word_id": "numbered",
                    "type": "provider_speaker_index",
                    "value": json!({"channel": 0, "speaker_index": 0}).to_string(),
                }),
                json!({
                    "id": "turn1:user_speaker_assignment:segment",
                    "word_id": "turn1",
                    "type": "user_speaker_assignment",
                    "value": json!({
                        "human_id": "alice",
                        "scope": "segment",
                        "word_ids": ["turn1", "turn2"],
                        "extend_to_adjacent": false,
                    })
                    .to_string(),
                }),
            ],
        };

        unify_speaker_index(&mut transcript, &["numbered".into(), "turn1".into()], 0);

        let rendered = anlg_transcript::render_transcript_segments(RenderTranscriptRequest {
            transcripts: vec![transcript.render_input().unwrap()],
            speaker_context: None,
            preview: None,
            participant_human_ids: Vec::new(),
            self_human_id: None,
            humans: vec![RenderTranscriptHuman {
                human_id: "alice".into(),
                name: "Alice".into(),
            }],
        });
        let speaker_for = |word_id: &str| {
            rendered
                .iter()
                .find(|seg| seg.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                .map(|seg| (seg.key.speaker_index, seg.key.speaker_human_id.clone()))
                .unwrap()
        };
        assert_eq!(speaker_for("numbered"), (Some(0), None));
        assert_eq!(speaker_for("turn1"), (Some(0), None));
        assert_eq!(
            speaker_for("turn2"),
            (None, Some("alice".into())),
            "unselected turn in the same multi-turn hint must retain its saved speaker"
        );
        let retained_hint = transcript
            .hints
            .iter()
            .find(|hint| hint["type"] == "user_speaker_assignment")
            .expect("retained segment hint should still exist");
        assert_eq!(retained_hint["word_id"], "turn2");
        assert_eq!(retained_hint["id"], "turn2:user_speaker_assignment:segment");
    }

    #[tokio::test]
    async fn unnumbered_apply_to_all_fans_out_across_matching_transcripts_in_session() {
        use anlg_transcript::{ChannelProfile, FinalizedWord, SegmentKey, WordState};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Resumed')").await;
        sql("INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES
              ('t1', 's', 0, 1000, '[{"id":"w1","text":"First","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote1","start_ms":300,"end_ms":500,"channel":1}]'),
              ('t2', 's', 2000, 3000, '[{"id":"w3","text":"Second","start_ms":0,"end_ms":200,"channel":0},{"id":"w4","text":"Remote2","start_ms":300,"end_ms":500,"channel":1}]')"#,
        )
        .await;

        let store = TranscriptStore(runtime.clone());
        store
            .journal(
                "t2".into(),
                "delta-1".into(),
                LiveTranscriptDelta {
                    new_words: vec![FinalizedWord {
                        id: "w5".into(),
                        text: "LiveResumed".into(),
                        start_ms: 600,
                        end_ms: 800,
                        channel: 0,
                        state: WordState::Final,
                        speaker_index: None,
                    }],
                    replaced_ids: Vec::new(),
                    partials: Vec::new(),
                },
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };
        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "w1".into(),
                    human_id: "alice".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: key.clone(),
                        speaker_label: "Speaker 1".into(),
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let load_labels = || async {
            let loaded = store
                .load(SessionId("s".into()), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            let find = |word_id: &str| {
                loaded
                    .segments
                    .iter()
                    .find(|seg| seg.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                    .map(|seg| seg.speaker_label.clone())
                    .unwrap()
            };
            (find("w1"), find("w2"), find("w3"), find("w4"), find("w5"))
        };

        let (w1, w2, w3, w4, w5) = load_labels().await;
        assert_eq!(w1, "Alice");
        assert_eq!(w3, "Alice", "second transcript stored turn must be named");
        assert_eq!(w5, "Alice", "second transcript live turn must be named");
        assert_ne!(w2, "Alice");
        assert_ne!(w4, "Alice");

        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "w1".into(),
                    human_id: "bob".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: SegmentKey {
                            speaker_human_id: Some("alice".into()),
                            ..key
                        },
                        speaker_label: "Alice".into(),
                    },
                },
                Some("alice".into()),
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let (w1, w2, w3, w4, w5) = load_labels().await;
        assert_eq!(w1, "Bob");
        assert_eq!(w3, "Bob");
        assert_eq!(w5, "Bob");
        assert_ne!(w2, "Bob");
        assert_ne!(w4, "Bob");

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn numbered_apply_to_all_never_names_another_voice_that_reuses_the_number() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        for sql in [
            "INSERT INTO sessions (id, title) VALUES ('s', 'Resumed Call')",
            "INSERT INTO humans (id, name) VALUES ('ana', 'Ana'), ('ben', 'Ben')",
            "INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-ana', 's', 'ana', 'auto'), ('p-ben', 's', 'ben', 'auto')",
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, speaker_hints_json)
            VALUES
              ('t1', 's', 0, 1000,
               '[{"id":"mic","text":"Mic","start_ms":0,"end_ms":100,"channel":0},{"id":"first","text":"First","start_ms":200,"end_ms":300,"channel":1},{"id":"other","text":"Other","start_ms":400,"end_ms":500,"channel":1},{"id":"again","text":"Again","start_ms":600,"end_ms":700,"channel":1}]',
               '[{"id":"h1","word_id":"mic","type":"provider_speaker_index","value":"{\"channel\":0,\"speaker_index\":0}"},{"id":"h2","word_id":"first","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":0}"},{"id":"h3","word_id":"other","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":1}"},{"id":"h4","word_id":"again","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":0}"}]'),
              ('t2', 's', 5000, 6000,
               '[{"id":"resumed","text":"Resumed","start_ms":0,"end_ms":100,"channel":1}]',
               '[{"id":"h5","word_id":"resumed","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":0}"}]')"#,
        ] {
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
        }

        let store = TranscriptStore(runtime.clone());
        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "first".into(),
                    human_id: "ana".into(),
                    scope: SpeakerScope::All {
                        channel: 1,
                        speaker_index: 0,
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let loaded = store
            .load(SessionId("s".into()), CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        let named: Vec<&str> = loaded
            .segments
            .iter()
            .filter(|segment| segment.speaker_label == "Ana")
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(named, ["First", "Again"]);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn apply_to_all_keeps_a_name_from_the_call_apart_from_a_number_that_reads_the_same() {
        for (clicked, renamed) in [
            ("guest1", ["guest1", "guest2"]),
            ("unknown1", ["unknown1", "unknown2"]),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            for sql in [
                r#"INSERT INTO sessions (id, title, metadata_json) VALUES ('s', 'Sync', '{"speaker_context":{"intervals":[],"meetings":[{"capture_id":"call","started_at_ms":0,"ended_at_ms":80000,"provider_restarts_ms":[40000],"browser":{"platform":"google_meet","participants":[{"id":"me","name":"Me","is_self":true},{"id":"guest","name":"Speaker 1"},{"id":"third","name":"Cy"}],"rosters":[{"at_ms":0,"participants":[0,1],"count":2},{"at_ms":40000,"participants":[0,1,2],"count":3}],"last_heard_ms":80000}}]}}')"#,
                "INSERT INTO humans (id, name) VALUES ('ana', 'Ana')",
                r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                VALUES ('t', 's', 0, 80000, '[{"id":"guest1","text":"One","start_ms":5000,"end_ms":5500,"channel":1},{"id":"guest2","text":"Two","start_ms":30000,"end_ms":30500,"channel":1},{"id":"unknown1","text":"Three","start_ms":45000,"end_ms":45500,"channel":1},{"id":"unknown2","text":"Four","start_ms":60000,"end_ms":60500,"channel":1}]')"#,
            ] {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
            }
            let store = TranscriptStore(runtime.clone());
            let segments = || async {
                store
                    .load(SessionId("s".into()), CancellationToken::new())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
                    .segments
            };
            let before = segments().await;
            assert!(
                before
                    .iter()
                    .all(|segment| segment.speaker_label == "Speaker 1")
            );
            let target = before
                .iter()
                .find(|segment| {
                    segment
                        .words
                        .iter()
                        .any(|word| word.id.as_deref() == Some(clicked))
                })
                .unwrap();

            store
                .assign_participant(
                    SessionId("s".into()),
                    SpeakerAssignment {
                        transcript_id: "t".into(),
                        anchor: clicked.into(),
                        human_id: "ana".into(),
                        scope: SpeakerScope::AllUnnumbered {
                            key: target.key.clone(),
                            speaker_label: target.speaker_label.clone(),
                        },
                    },
                    None,
                    None,
                )
                .unwrap()
                .receive()
                .await
                .unwrap();

            let after = segments().await;
            let named: Vec<&str> = after
                .iter()
                .filter(|segment| segment.speaker_label == "Ana")
                .flat_map(|segment| segment.words.iter().filter_map(|word| word.id.as_deref()))
                .collect();
            assert_eq!(named, renamed);

            runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn unnumbered_remote_and_mixed_apply_to_all_stays_within_selected_transcript() {
        use anlg_transcript::{ChannelProfile, FinalizedWord, SegmentKey, WordState};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Two Calls')").await;
        sql("INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob'), ('carol', 'Carol')").await;
        sql("INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-alice', 's', 'alice', 'manual'), ('p-bob', 's', 'bob', 'manual')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES
              ('t1', 's', 0, 2000, '[{"id":"r1a","text":"AliceTurn1","start_ms":0,"end_ms":200,"channel":1},{"id":"m1a","text":"Mixed1a","start_ms":300,"end_ms":500,"channel":2},{"id":"r1b","text":"AliceTurn2","start_ms":600,"end_ms":800,"channel":1},{"id":"m1b","text":"Mixed1b","start_ms":900,"end_ms":1100,"channel":2}]'),
              ('t2', 's', 5000, 7000, '[{"id":"r2","text":"BobTurn","start_ms":0,"end_ms":200,"channel":1},{"id":"m2","text":"Mixed2","start_ms":300,"end_ms":500,"channel":2}]')"#,
        )
        .await;

        let store = TranscriptStore(runtime.clone());
        store
            .journal(
                "t2".into(),
                "delta-remote".into(),
                LiveTranscriptDelta {
                    new_words: vec![FinalizedWord {
                        id: "r2_live".into(),
                        text: "BobLive".into(),
                        start_ms: 600,
                        end_ms: 800,
                        channel: 1,
                        state: WordState::Final,
                        speaker_index: None,
                    }],
                    replaced_ids: Vec::new(),
                    partials: Vec::new(),
                },
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        let label_for = |word_id: &'static str| {
            let store = store.clone();
            async move {
                let loaded = store
                    .load(SessionId("s".into()), CancellationToken::new())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                loaded
                    .segments
                    .iter()
                    .find(|seg| seg.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                    .map(|seg| seg.speaker_label.clone())
                    .unwrap()
            }
        };

        let remote_label = label_for("r1a").await;
        let mixed_label = label_for("m1a").await;
        assert_eq!(label_for("r2").await, remote_label);
        assert_eq!(label_for("m2").await, mixed_label);

        let remote_key = SegmentKey {
            channel: ChannelProfile::RemoteParty,
            speaker_index: None,
            speaker_human_id: None,
        };
        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "r1a".into(),
                    human_id: "alice".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: remote_key.clone(),
                        speaker_label: remote_label,
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(label_for("r1a").await, "Alice");
        assert_eq!(
            label_for("r1b").await,
            "Alice",
            "other remote turns in the selected transcript must be named"
        );
        assert_ne!(
            label_for("r2").await,
            "Alice",
            "second call's remote caller must not be overwritten"
        );
        assert_ne!(
            label_for("r2_live").await,
            "Alice",
            "second call's live remote turn must not be overwritten"
        );

        let mixed_key = SegmentKey {
            channel: ChannelProfile::MixedCapture,
            speaker_index: None,
            speaker_human_id: None,
        };
        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "m1a".into(),
                    human_id: "bob".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: mixed_key,
                        speaker_label: mixed_label,
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(label_for("m1a").await, "Bob");
        assert_eq!(
            label_for("m1b").await,
            "Bob",
            "other mixed-channel turns in the selected transcript must be named"
        );
        assert_ne!(
            label_for("m2").await,
            "Bob",
            "second call's mixed-channel turn must not be overwritten"
        );

        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t2".into(),
                    anchor: "r2".into(),
                    human_id: "alice".into(),
                    scope: SpeakerScope::Segment {
                        word_ids: vec!["r2".into()],
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t1".into(),
                    anchor: "r1a".into(),
                    human_id: "carol".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: SegmentKey {
                            speaker_human_id: Some("alice".into()),
                            ..remote_key
                        },
                        speaker_label: "Alice".into(),
                    },
                },
                Some("alice".into()),
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(label_for("r1a").await, "Carol");
        assert_eq!(label_for("r1b").await, "Carol");
        assert_eq!(label_for("r2").await, "Carol");
        assert_ne!(label_for("r2_live").await, "Carol");

        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn split_segment_speaker_isolates_cursor_and_selection_ranges_preserving_timestamps_and_hints()
    {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let render = |transcript: &Transcript| {
            anlg_transcript::render_transcript_segments(RenderTranscriptRequest {
                transcripts: vec![transcript.render_input().unwrap()],
                speaker_context: None,
                preview: None,
                participant_human_ids: Vec::new(),
                self_human_id: None,
                humans: vec![
                    RenderTranscriptHuman {
                        human_id: "alice".into(),
                        name: "Alice".into(),
                    },
                    RenderTranscriptHuman {
                        human_id: "bob".into(),
                        name: "Bob".into(),
                    },
                ],
            })
        };

        let mut transcript = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Hello", 0, 100),
                word("w1", "world", 100, 200),
                word("w2", "again", 200, 300),
                word("w3", "untouched", 400, 500),
            ],
            hints: Vec::new(),
        };
        let assigned = split_segment_speaker(
            &mut transcript,
            &["w0".into(), "w1".into(), "w2".into()],
            "Hello world again  ",
            15..19,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(assigned, Some(1));
        assert_eq!(transcript.words.len(), 5);
        assert_eq!(
            (
                transcript.words[2].id.as_str(),
                transcript.words[2].text.as_str(),
                transcript.words[2].start_ms,
                transcript.words[2].end_ms,
            ),
            ("w2", "aga", 200, 260)
        );
        assert_eq!(
            (
                transcript.words[3].text.as_str(),
                transcript.words[3].start_ms,
                transcript.words[3].end_ms,
            ),
            ("in", 260, 300)
        );
        assert_eq!(transcript.words[4].id, "w3");
        let segments = render(&transcript);
        let summary: Vec<(&str, &str)> = segments
            .iter()
            .map(|seg| (seg.speaker_label.as_str(), seg.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("Speaker 1", "Hello world aga"),
                ("Bob", "in"),
                ("Speaker 1", "untouched"),
            ]
        );

        let mut single_word = Transcript {
            id: "t2".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![word("only", "Alpha beta gamma", 1000, 2600)],
            hints: vec![
                json!({
                    "id": "only:provider_speaker_index",
                    "word_id": "only",
                    "type": "provider_speaker_index",
                    "value": json!({"channel": 0, "speaker_index": 0}).to_string(),
                }),
                json!({
                    "id": "only:user_speaker_assignment:segment",
                    "word_id": "only",
                    "type": "user_speaker_assignment",
                    "value": json!({
                        "human_id": "alice",
                        "scope": "segment",
                        "word_ids": ["only"],
                        "extend_to_adjacent": false,
                    })
                    .to_string(),
                }),
            ],
        };
        split_segment_speaker(
            &mut single_word,
            &["only".into()],
            "Alpha beta gamma",
            6..10,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(single_word.words.len(), 3);
        for pair in single_word.words.windows(2) {
            assert!(pair[0].start_ms <= pair[0].end_ms);
            assert!(pair[0].end_ms <= pair[1].start_ms);
            assert!(pair[1].start_ms <= pair[1].end_ms);
        }
        assert_eq!(single_word.words[0].start_ms, 1000);
        assert_eq!(single_word.words[2].end_ms, 2600);
        let segments = render(&single_word);
        let summary: Vec<(&str, Option<i32>, &str)> = segments
            .iter()
            .map(|seg| {
                (
                    seg.speaker_label.as_str(),
                    seg.key.speaker_index,
                    seg.text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Alice", Some(0), "Alpha"),
                ("Bob", Some(0), "beta"),
                ("Alice", Some(0), "gamma"),
            ]
        );
    }

    #[test]
    fn split_segment_speaker_preserves_multi_token_cue_boundaries_and_maps_edits() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 2,
            extra: Default::default(),
        };

        let mut cues = Transcript {
            id: "t-cues".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("c0", "Hello there", 0, 1000),
                word("c1", "Good morning", 1500, 2500),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut cues,
            &["c0".into(), "c1".into()],
            "Hello there Good morning",
            12..24,
            "bob",
            None,
        )
        .unwrap();
        let timings: Vec<(&str, &str, i64, i64)> = cues
            .words
            .iter()
            .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
            .collect();
        assert_eq!(
            timings,
            [
                ("c0", "Hello there", 0, 1000),
                ("c1", "Good morning", 1500, 2500),
            ]
        );

        let mut mixed = Transcript {
            id: "t-mixed".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Alpha beta", 0, 100),
                word("w1", "gamma", 100, 300),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut mixed,
            &["w0".into(), "w1".into()],
            "Alpha beta gamma",
            11..16,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(
            mixed
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [("Alpha beta", 0, 100), ("gamma", 100, 300)]
        );

        let mut mid_cue = Transcript {
            id: "t-mid-cue".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Alpha beta", 0, 100),
                word("w1", "gamma", 100, 300),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut mid_cue,
            &["w0".into(), "w1".into()],
            "Alpha beta gamma",
            6..10,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(
            mid_cue
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [("Alpha", 0, 60), ("beta", 60, 100), ("gamma", 100, 300)]
        );

        let mut edited = Transcript {
            id: "t-edited".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("c0", "Hello there", 0, 1000),
                word("c1", "Good morning", 1500, 2500),
            ],
            hints: Vec::new(),
        };
        let edited_text = "Hi everyone there Good morning";
        let split_at = edited_text.find("Good").unwrap();
        split_segment_speaker(
            &mut edited,
            &["c0".into(), "c1".into()],
            edited_text,
            split_at..edited_text.len(),
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(
            edited
                .words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("c0", "Hi everyone there", 0, 1000),
                ("c1", "Good morning", 1500, 2500),
            ]
        );
    }

    #[test]
    fn split_segment_speaker_preserves_order_for_overlapping_single_token_cues() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 2,
            extra: Default::default(),
        };
        let render = |transcript: &Transcript| {
            anlg_transcript::render_transcript_segments(RenderTranscriptRequest {
                transcripts: vec![transcript.render_input().unwrap()],
                speaker_context: None,
                preview: None,
                participant_human_ids: Vec::new(),
                self_human_id: None,
                humans: vec![RenderTranscriptHuman {
                    human_id: "bob".into(),
                    name: "Bob".into(),
                }],
            })
        };

        let mut early_split = Transcript {
            id: "t-overlap-early".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Hello", 0, 2000),
                word("w1", "world", 1500, 3000),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut early_split,
            &["w0".into(), "w1".into()],
            "Hello world",
            2..11,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(
            early_split
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [("He", 0, 800), ("llo", 800, 2000), ("world", 1500, 3000)]
        );

        let mut overlap = Transcript {
            id: "t-overlap".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Hello", 0, 2000),
                word("w1", "world", 1000, 3000),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut overlap,
            &["w0".into(), "w1".into()],
            "Hello world",
            4..11,
            "bob",
            None,
        )
        .unwrap();
        assert!(overlap.words.iter().all(|w| w.validate().is_ok()));
        assert_eq!(
            overlap
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [("Hell", 0, 1000), ("o", 1000, 2000), ("world", 1000, 3000)]
        );
        let rendered = render(&overlap);
        let summary: Vec<(&str, &str)> = rendered
            .iter()
            .map(|seg| (seg.speaker_label.as_str(), seg.text.as_str()))
            .collect();
        assert_eq!(summary, [("Speaker 1", "Hell"), ("Bob", "o world")]);

        let mut three_way = Transcript {
            id: "t-overlap-3".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("w0", "Hello", 0, 2000),
                word("w1", "world", 1000, 3000),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut three_way,
            &["w0".into(), "w1".into()],
            "Hello world",
            2..4,
            "bob",
            None,
        )
        .unwrap();
        assert!(three_way.words.iter().all(|w| w.validate().is_ok()));
        assert_eq!(
            three_way
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("He", 0, 800),
                ("ll", 800, 1000),
                ("o", 1000, 2000),
                ("world", 1000, 3000),
            ]
        );
        let rendered = render(&three_way);
        let summary: Vec<(&str, &str)> = rendered
            .iter()
            .map(|seg| (seg.speaker_label.as_str(), seg.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            [("Speaker 1", "He"), ("Bob", "ll"), ("Speaker 1", "o world"),]
        );
    }

    #[test]
    fn split_segment_speaker_rejects_changed_source_words_and_preserves_local_edits_when_unchanged()
    {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let initial_words = vec![word("w0", "Hello", 0, 100), word("w1", " world", 100, 200)];
        let expected_source = SplitExpectedSource {
            words: initial_words.iter().map(SplitSourceWord::from).collect(),
            pending_save_texts: Vec::new(),
            segment_key: Some(anlg_transcript::SegmentKey {
                channel: anlg_transcript::ChannelProfile::DirectMic,
                speaker_index: None,
                speaker_human_id: None,
            }),
            alignment_baseline: std::collections::HashMap::new(),
        };

        let mut stale_mid = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 1,
            sequence: 0,
            words: vec![
                word("w0", "Hello", 0, 100),
                word("w1", "wor", 100, 160),
                word("w2", "ld", 160, 200),
            ],
            hints: Vec::new(),
        };
        let err = split_segment_speaker(
            &mut stale_mid,
            &["w0".into(), "w1".into()],
            "Hello world",
            7..11,
            "alice",
            Some(&expected_source),
        )
        .unwrap_err();
        assert!(matches!(err, ServiceError::Conflict));
        assert_eq!(
            stale_mid
                .words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello", "wor", "ld"]
        );

        let mut stale_speaker = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 1,
            sequence: 0,
            words: initial_words.clone(),
            hints: vec![json!({
                "id": "w1:user_speaker_assignment:segment",
                "word_id": "w1",
                "type": "user_speaker_assignment",
                "value": json!({
                    "human_id": "bob",
                    "scope": "segment",
                    "word_ids": ["w1"],
                    "extend_to_adjacent": false,
                })
                .to_string(),
            })],
        };
        let err = split_segment_speaker(
            &mut stale_speaker,
            &["w0".into(), "w1".into()],
            "Hello world",
            7..11,
            "alice",
            Some(&expected_source),
        )
        .unwrap_err();
        assert!(matches!(err, ServiceError::Conflict));

        let mut unchanged = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: initial_words,
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut unchanged,
            &["w0".into(), "w1".into()],
            "Hi world",
            4..8,
            "alice",
            Some(&expected_source),
        )
        .unwrap();
        assert_eq!(
            unchanged
                .words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hi", "w", "orld"]
        );
    }

    #[test]
    fn three_way_overlapping_cue_split_preserves_middle_duration_and_order() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 2,
            extra: Default::default(),
        };

        let mut overlapping = Transcript {
            id: "t-overlap-middle".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("c0", "Alpha beta gamma", 0, 2000),
                word("c1", "Next", 500, 3000),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut overlapping,
            &["c0".into(), "c1".into()],
            "Alpha beta gamma Next",
            6..10,
            "bob",
            None,
        )
        .unwrap();
        assert!(overlapping.words.iter().all(|w| w.validate().is_ok()));
        let timings: Vec<(&str, i64, i64)> = overlapping
            .words
            .iter()
            .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
            .collect();
        assert_eq!(
            timings,
            [
                ("Alpha", 0, 188),
                ("beta", 188, 313),
                ("gamma", 313, 2000),
                ("Next", 500, 3000),
            ]
        );
        assert!(timings[1].1 < timings[1].2);
        assert!(timings[1].1 < timings[2].1);
        assert!(timings[2].1 <= timings[3].1);

        let mut tight = Transcript {
            id: "t-overlap-tight".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![
                word("c0", "Alpha beta gamma", 100, 2000),
                word("c1", "Next", 101, 3000),
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut tight,
            &["c0".into(), "c1".into()],
            "Alpha beta gamma Next",
            6..10,
            "bob",
            None,
        )
        .unwrap();
        assert!(tight.words.iter().all(|w| w.validate().is_ok()));
        assert_eq!(
            tight
                .words
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("Alpha", 100, 100),
                ("beta", 100, 101),
                ("gamma", 101, 2000),
                ("Next", 101, 3000),
            ]
        );
    }

    #[test]
    fn split_segment_speaker_preserves_word_without_fragmenting_when_choosing_current_speaker() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let bob_hint = |ids: &[&str]| {
            json!({
                "id": format!("{}:user_speaker_assignment:segment", ids[0]),
                "word_id": ids[0],
                "type": "user_speaker_assignment",
                "value": json!({
                    "human_id": "bob",
                    "scope": "segment",
                    "word_ids": ids,
                    "extend_to_adjacent": false,
                })
                .to_string(),
            })
        };

        let mut unchanged = Transcript {
            id: "t-same-speaker".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![word("w0", "world", 0, 500)],
            hints: vec![bob_hint(&["w0"])],
        };
        let mutated =
            split_segment_speaker(&mut unchanged, &["w0".into()], "world", 1..3, "bob", None)
                .unwrap();
        assert_eq!(mutated, None);
        assert_eq!(unchanged.words.len(), 1);
        assert_eq!(unchanged.words[0].text, "world");

        let mut edited = Transcript {
            id: "t-same-speaker-edit".into(),
            started_at: 0,
            revision: 0,
            sequence: 0,
            words: vec![word("w0", "Hello", 0, 200), word("w1", " world", 200, 500)],
            hints: vec![bob_hint(&["w0", "w1"])],
        };
        let mutated = split_segment_speaker(
            &mut edited,
            &["w0".into(), "w1".into()],
            "Hi world",
            4..6,
            "bob",
            None,
        )
        .unwrap();
        assert_eq!(mutated, Some(0));
        assert_eq!(
            edited
                .words
                .iter()
                .map(|w| (w.id.as_str(), w.text.trim()))
                .collect::<Vec<_>>(),
            [("w0", "Hi"), ("w1", "world")]
        );
    }

    #[test]
    fn cue_alignment_baseline_restores_emptied_cue_on_undo_without_shifting_other_edits() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let mut words = vec![
            word("w0", "Hello", 0, 200),
            word("w1", " world", 1000, 1200),
            word("w2", " today", 2000, 2200),
        ];
        let ids = ["w0", "w1", "w2"].map(String::from);
        let baseline: std::collections::HashMap<String, String> = [
            ("w0".into(), "Hello".into()),
            ("w1".into(), "world".into()),
            ("w2".into(), "today".into()),
        ]
        .into_iter()
        .collect();

        segment_text(&mut words, &ids, "Hello today", &baseline);
        assert_eq!(
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            ["Hello", "", "today"]
        );

        let mut edited_other = words.clone();
        segment_text(&mut edited_other, &ids, "Hello tomorrow", &baseline);
        assert_eq!(
            edited_other
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello", 0),
                ("w1", "", 1000),
                ("w2", "tomorrow", 2000)
            ]
        );

        segment_text(&mut words, &ids, "Hello world today", &baseline);
        assert_eq!(
            words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello", 0, 200),
                ("w1", "world", 1000, 1200),
                ("w2", "today", 2000, 2200),
            ]
        );
    }

    #[test]
    fn replacement_with_deleted_word_spelling_does_not_inherit_deleted_timestamp() {
        let word = |id: &str, text: &str, start_ms: i64, end_ms: i64| Word {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms,
            channel: 0,
            extra: Default::default(),
        };
        let ids = ["w0", "w1", "w2"].map(String::from);
        let baseline: std::collections::HashMap<String, String> = [
            ("w0".into(), "Hello".into()),
            ("w1".into(), "world".into()),
            ("w2".into(), "today".into()),
        ]
        .into_iter()
        .collect();
        let mut after_delete = vec![
            word("w0", "Hello", 0, 200),
            word("w1", " world", 1000, 1200),
            word("w2", " today", 2000, 2200),
        ];
        segment_text(&mut after_delete, &ids, "Hello today", &baseline);

        let mut replace_following = after_delete.clone();
        segment_text(&mut replace_following, &ids, "Hello world", &baseline);
        assert_eq!(
            replace_following
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [("w0", "Hello", 0), ("w1", "", 1000), ("w2", "world", 2000),]
        );

        let mut replace_preceding = after_delete.clone();
        segment_text(&mut replace_preceding, &ids, "world today", &baseline);
        assert_eq!(
            replace_preceding
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [("w0", "world", 0), ("w1", "", 1000), ("w2", "today", 2000),]
        );

        let mut append_after = after_delete.clone();
        segment_text(&mut append_after, &ids, "Hello today world", &baseline);
        assert_eq!(
            append_after
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello", 0),
                ("w1", "", 1000),
                ("w2", "today world", 2000),
            ]
        );

        let mut insert_phrase = after_delete;
        segment_text(
            &mut insert_phrase,
            &ids,
            "Hello brand new world today",
            &baseline,
        );
        assert_eq!(
            insert_phrase
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello brand new world", 0),
                ("w1", "", 1000),
                ("w2", "today", 2000),
            ]
        );
    }

    #[tokio::test]
    async fn queued_segment_saves_advance_cue_baseline_consistently_between_writes_and_projection()
    {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Queued Baseline Sync')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 3000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w1","text":" world","start_ms":1000,"end_ms":1200,"channel":0},
              {"id":"w2","text":" today","start_ms":2000,"end_ms":2200,"channel":0}
            ]')"#,
        )
        .await;

        let store = TranscriptStore(runtime.clone());
        let initial_words = vec![
            SplitSourceWord {
                id: "w0".into(),
                text: "Hello".into(),
                start_ms: 0,
                end_ms: 200,
                channel: 0,
            },
            SplitSourceWord {
                id: "w1".into(),
                text: " world".into(),
                start_ms: 1000,
                end_ms: 1200,
                channel: 0,
            },
            SplitSourceWord {
                id: "w2".into(),
                text: " today".into(),
                start_ms: 2000,
                end_ms: 2200,
                channel: 0,
            },
        ];
        let ids: Vec<String> = ["w0", "w1", "w2"].map(String::from).into();
        let initial_baseline: std::collections::HashMap<String, String> = [
            ("w0".into(), "Hello".into()),
            ("w1".into(), "world".into()),
            ("w2".into(), "today".into()),
        ]
        .into_iter()
        .collect();
        let segment_key = anlg_transcript::SegmentKey {
            channel: anlg_transcript::ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };
        let expected_with = |pending: &[&str]| SplitExpectedSource {
            words: initial_words.clone(),
            pending_save_texts: pending.iter().map(|s| (*s).to_owned()).collect(),
            segment_key: Some(segment_key.clone()),
            alignment_baseline: initial_baseline.clone(),
        };

        let r1 = store
            .edit_segment_text(
                "t".into(),
                ids.clone(),
                "Hello earth today".into(),
                initial_baseline.clone(),
                Some(expected_with(&[])),
            )
            .unwrap();
        let r2 = store
            .edit_segment_text(
                "t".into(),
                ids.clone(),
                "Hello today".into(),
                initial_baseline.clone(),
                Some(expected_with(&["Hello earth today"])),
            )
            .unwrap();
        let r3 = store
            .edit_segment_text(
                "t".into(),
                ids.clone(),
                "Hello earth today".into(),
                initial_baseline.clone(),
                Some(expected_with(&["Hello earth today", "Hello today"])),
            )
            .unwrap();
        let r4 = store
            .edit_segment_text(
                "t".into(),
                ids.clone(),
                "Hi earth today".into(),
                initial_baseline.clone(),
                Some(expected_with(&[
                    "Hello earth today",
                    "Hello today",
                    "Hello earth today",
                ])),
            )
            .unwrap();

        let c1 = r1.receive().await.unwrap();
        let c2 = r2.receive().await.unwrap();
        let c3 = r3.receive().await.unwrap();
        let c4 = r4.receive().await.unwrap();

        let projected = project_segment_text_sources(
            &initial_words,
            &[
                "Hello earth today".into(),
                "Hello today".into(),
                "Hello earth today".into(),
                "Hi earth today".into(),
            ],
            &initial_baseline,
        );
        assert_eq!(
            projected,
            vec![c1.words, c2.words, c3.words.clone(), c4.words.clone()]
        );
        assert_eq!(
            c3.words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello", 0),
                ("w1", "earth", 1000),
                ("w2", "today", 2000),
            ],
            "third queued save must restore 'earth' onto its own w1 cue using the advanced baseline"
        );
        assert_eq!(
            c4.words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hi", 0),
                ("w1", "earth", 1000),
                ("w2", "today", 2000),
            ],
        );

        let mut after_delete = Transcript {
            id: "t".into(),
            started_at: 0,
            revision: 2,
            sequence: 0,
            words: vec![
                Word {
                    id: "w0".into(),
                    text: "Hello".into(),
                    start_ms: 0,
                    end_ms: 200,
                    channel: 0,
                    extra: Default::default(),
                },
                Word {
                    id: "w1".into(),
                    text: String::new(),
                    start_ms: 1000,
                    end_ms: 1200,
                    channel: 0,
                    extra: Default::default(),
                },
                Word {
                    id: "w2".into(),
                    text: "today".into(),
                    start_ms: 2000,
                    end_ms: 2200,
                    channel: 0,
                    extra: Default::default(),
                },
            ],
            hints: Vec::new(),
        };
        split_segment_speaker(
            &mut after_delete,
            &ids,
            "Hello earth today",
            6..11,
            "bob",
            Some(&expected_with(&["Hello earth today", "Hello today"])),
        )
        .unwrap();
        assert_eq!(
            after_delete
                .words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hello", 0, 200),
                ("w1", "earth", 1000, 1200),
                ("w2", "today", 2000, 2200),
            ]
        );

        sql(r#"UPDATE transcripts SET words_json = '[
              {"id":"w0","text":"Hello earth","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w1","text":"","start_ms":1000,"end_ms":1200,"channel":0},
              {"id":"w2","text":"today","start_ms":2000,"end_ms":2200,"channel":0}
            ]', content_revision = content_revision + 1 WHERE id = 't'"#)
        .await;
        let err = store
            .edit_segment_text(
                "t".into(),
                ids.clone(),
                "Hi earth today".into(),
                initial_baseline.clone(),
                Some(expected_with(&[
                    "Hello earth today",
                    "Hello today",
                    "Hello earth today",
                ])),
            )
            .unwrap()
            .receive()
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::Conflict));

        let snapshot = store.snapshot("t".into()).unwrap().receive().await.unwrap();
        assert_eq!(
            snapshot
                .words
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str()))
                .collect::<Vec<_>>(),
            [("w0", "Hello earth"), ("w1", ""), ("w2", "today")],
            "rejected save must leave the external edit intact"
        );

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn own_mic_resolves_to_selected_self_contact_falls_back_on_blank_and_reverts_when_cleared()
     {
        use crate::workspace::contacts::ops::{self, Field, Kind, Write};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Sync')").await;
        sql("INSERT INTO humans (id, name) VALUES ('me', 'Jane Doe'), ('blank', '   ')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[{"id":"w1","text":"My line","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote line","start_ms":300,"end_ms":500,"channel":1}]')"#,
        )
        .await;

        let store = TranscriptStore(runtime.clone());
        let labels = || async {
            let loaded = store
                .load(SessionId("s".into()), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap();
            loaded
                .segments
                .into_iter()
                .map(|seg| seg.speaker_label.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(labels().await, ["You", "Speaker 1"]);

        ops::submit(&runtime, Write::SetSelfHuman(Some("me".into())))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(labels().await, ["Jane Doe", "Speaker 1"]);

        ops::submit(&runtime, Write::SetSelfHuman(Some("blank".into())))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(labels().await, ["You", "Speaker 1"]);

        ops::submit(
            &runtime,
            Write::UpdateHuman {
                id: "blank".into(),
                field: Field::Name,
                value: "Alex Park".into(),
            },
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(labels().await, ["Alex Park", "Speaker 1"]);

        ops::submit(&runtime, Write::Delete(Kind::Human, "blank".into()))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(labels().await, ["You", "Speaker 1"]);

        ops::submit(&runtime, Write::SetSelfHuman(Some("me".into())))
            .unwrap()
            .receive()
            .await
            .unwrap();
        sql(r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":1000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#).await;
        assert_eq!(labels().await, ["Speaker 1", "Speaker 2"]);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn summary_and_chat_transcript_numbers_remote_voices_beside_the_only_other_participant() {
        use crate::workspace::contacts::ops::{self, Write};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title, owner_user_id) VALUES ('s', 'Sync', 'account')")
            .await;
        sql("INSERT INTO humans (id, name) VALUES ('me', 'Jane Doe'), ('ana', 'Ana Lima'), ('ben', 'Ben Ortiz'), ('account', '')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[{"id":"w1","text":"My line","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote line","start_ms":300,"end_ms":500,"channel":1}]')"#,
        )
        .await;
        sql("INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-me', 's', 'me', 'manual'), ('p-account', 's', 'account', 'manual'), ('p-ana', 's', 'ana', 'auto')").await;
        ops::submit(&runtime, Write::SetSelfHuman(Some("me".into())))
            .unwrap()
            .receive()
            .await
            .unwrap();

        let store = TranscriptStore(runtime.clone());
        let labels = || async {
            store
                .load(SessionId("s".into()), CancellationToken::new())
                .unwrap()
                .receive()
                .await
                .unwrap()
                .segments
                .into_iter()
                .map(|seg| seg.speaker_label.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(labels().await, ["Jane Doe", "Speaker 1"]);

        sql("INSERT INTO session_participants (id, session_id, human_id, display_name, source) VALUES ('p-guest', 's', '', 'Cy Park', 'auto')").await;
        assert_eq!(labels().await, ["Jane Doe", "Speaker 1"]);

        sql("UPDATE session_participants SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'p-guest'").await;
        sql("INSERT INTO session_participants (id, session_id, human_id, source) VALUES ('p-ben', 's', 'ben', 'manual')").await;
        assert_eq!(labels().await, ["Jane Doe", "Speaker 1"]);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unnumbered_apply_to_all_excludes_imported_anonymous_speakers_when_local_self_is_cleared()
     {
        use anlg_transcript::{ChannelProfile, SegmentKey};

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |sql: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        sql("INSERT INTO sessions (id, title) VALUES ('s', 'Imported Anon Plus Local')").await;
        sql("INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')").await;
        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, metadata_json, words_json)
            VALUES
              ('t_anon', 's', 0, 1000, '{"self_human_id":""}', '[{"id":"a1","text":"Anon1","start_ms":0,"end_ms":200,"channel":0},{"id":"ar1","text":"Remote","start_ms":300,"end_ms":500,"channel":1},{"id":"a2","text":"Anon2","start_ms":600,"end_ms":800,"channel":0}]'),
              ('t_local1', 's', 2000, 3000, '{}', '[{"id":"l1","text":"Local1","start_ms":0,"end_ms":200,"channel":0}]'),
              ('t_local2', 's', 4000, 5000, '{}', '[{"id":"l2","text":"Local2","start_ms":0,"end_ms":200,"channel":0}]')"#,
        )
        .await;

        let store = TranscriptStore(runtime.clone());
        let label_for = |word_id: &'static str| {
            let store = store.clone();
            async move {
                let loaded = store
                    .load(SessionId("s".into()), CancellationToken::new())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                loaded
                    .segments
                    .iter()
                    .find(|seg| seg.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                    .map(|seg| seg.speaker_label.clone())
                    .unwrap()
            }
        };

        assert_eq!(label_for("a1").await, "You");
        assert_eq!(label_for("a2").await, "You");
        assert_eq!(label_for("l1").await, "You");
        assert_eq!(label_for("l2").await, "You");

        let direct_mic_key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };

        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t_local1".into(),
                    anchor: "l1".into(),
                    human_id: "alice".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: direct_mic_key.clone(),
                        speaker_label: "You".into(),
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(label_for("l1").await, "Alice");
        assert_eq!(
            label_for("l2").await,
            "Alice",
            "matching local turns must still fan out when no self contact is selected"
        );
        assert_eq!(
            label_for("a1").await,
            "You",
            "imported anonymous turn must not be overwritten by local Apply to all"
        );
        assert_eq!(label_for("a2").await, "You");

        sql(
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, metadata_json, words_json)
            VALUES ('t_local3', 's', 6000, 7000, '{}', '[{"id":"l3","text":"Local3","start_ms":0,"end_ms":200,"channel":0}]')"#,
        )
        .await;
        assert_eq!(label_for("l3").await, "You");

        store
            .assign_participant(
                SessionId("s".into()),
                SpeakerAssignment {
                    transcript_id: "t_anon".into(),
                    anchor: "a1".into(),
                    human_id: "bob".into(),
                    scope: SpeakerScope::AllUnnumbered {
                        key: direct_mic_key,
                        speaker_label: "You".into(),
                    },
                },
                None,
                None,
            )
            .unwrap()
            .receive()
            .await
            .unwrap();

        assert_eq!(label_for("a1").await, "Bob");
        assert_eq!(label_for("a2").await, "Bob");
        assert_eq!(
            label_for("l3").await,
            "You",
            "imported anonymous Apply to all must not overwrite resumed local turns"
        );

        runtime.shutdown().await.unwrap();
    }
}
