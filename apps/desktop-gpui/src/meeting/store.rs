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
}

#[derive(Clone)]
pub struct SpeakerAssignment {
    pub transcript_id: Arc<str>,
    pub anchor: String,
    pub human_id: String,
    pub scope: SpeakerScope,
}

#[derive(Clone)]
pub enum SpeakerScope {
    All {
        channel: i32,
        speaker_index: i32,
    },
    /// Every segment in the selected transcript (and across other session transcripts when the
    /// speaker is already identified or on `DirectMic`) rendering with the same unnumbered speaker
    /// key and rendered speaker label, persisted as a word-scoped (`"segment"`) assignment.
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
                transcripts.push(load(&services, id.into()).await?);
            }
            let self_identity = super::speaker::load_self_identity(&services).await?;
            let speaker_context =
                super::speaker::load_session_speaker_context(&services, &session.0).await?;
            let participant_rows = services.executor.execute(
                "SELECT DISTINCT human_id FROM session_participants WHERE session_id = ? AND deleted_at IS NULL AND human_id <> '' AND source <> 'excluded'".into(),
                vec![json!(session)],
            ).await.map_err(failure)?;
            let participant_human_ids = participant_rows
                .into_iter()
                .filter_map(|row| row["human_id"].as_str().map(str::to_owned))
                .collect();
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
                speaker_context,
                participant_human_ids,
                self_identity.human_id.clone(),
                humans,
            )
            .into_iter()
            .map(Arc::new)
            .collect();
            Ok(SessionTranscript { segments, transcripts, self_identity })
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
                    snapshot.words.remove(index);
                }
            }
            Ok(())
        })
    }

    /// Shipping's `updateTranscriptSegmentText`: one edited segment's text back onto its
    /// words, token by token, the last word taking the rest.
    pub fn edit_segment_text(
        &self,
        id: Arc<str>,
        word_ids: Vec<String>,
        text: String,
    ) -> Result<Reply<()>> {
        self.mutate(id, move |snapshot| {
            segment_text(&mut snapshot.words, &word_ids, &text);
            Ok(())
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

    /// One person for assignments in several transcripts (the selection bar's Change speaker),
    /// committed together; every assignment must name the same person.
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
            // Render the complete current session transcripts (including all replayed live deltas)
            // so unnumbered Apply to all never misses live turns outside a capped preview or stale baseline.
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
                    Vec::new(),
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
                        Vec::new(),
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
                            let (target_key, target_label, target_provisional_human_id) =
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
                                target_provisional_human_id,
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

    /// Shipping's `mergeTranscriptSegments`: the words join the first selected segment's
    /// speaker, assigned to its person when it has one, otherwise renumbered to its provider
    /// speaker index.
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

fn segment_text(words: &mut [Word], word_ids: &[String], text: &str) {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let selected: Vec<usize> = words
        .iter()
        .enumerate()
        .filter(|(_, word)| word_ids.contains(&word.id))
        .map(|(index, _)| index)
        .collect();
    for (position, index) in selected.iter().enumerate() {
        let next = if position + 1 == selected.len() {
            tokens.get(position..).unwrap_or_default().join(" ")
        } else {
            tokens.get(position).copied().unwrap_or_default().to_owned()
        };
        if words[*index].text != next {
            words[*index].text = next;
        }
    }
}

enum SegmentHintTrim {
    NotSegment(Value),
    Retained(Value),
    Removed,
}

/// Removes `removed` word IDs from a word-scoped (`"segment"`) speaker assignment hint.
/// Keeps remaining word IDs intact and re-anchors the hint when its anchor word was removed
/// or its id collides with `reserved_id`.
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
    if existing["scope"] != "segment" {
        return SegmentHintTrim::NotSegment(hint);
    }
    let Some(ids) = existing["word_ids"].as_array() else {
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
        existing["word_ids"] = json!(remaining);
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

/// Shipping's `unifyProviderSpeakerIndex`: the words' provider speaker index becomes
/// `speaker_index`, and person assignments are stripped from those words while keeping
/// any unselected words in multi-turn segment hints intact.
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
                Some(
                    segment
                        .provisional_speaker
                        .as_ref()
                        .and_then(|provisional| provisional.human_id.as_deref()),
                ),
            )
        })
        .unwrap_or((fallback_key, fallback_label, None))
}

fn matching_speaker_word_ids(
    rendered: &[RenderedTranscriptSegment],
    transcript_words: &std::collections::HashSet<&str>,
    target_key: &anlg_transcript::SegmentKey,
    target_label: &str,
    target_provisional_human_id: Option<Option<&str>>,
) -> Vec<String> {
    let mut word_ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for segment in rendered {
        if &segment.key != target_key
            || segment.speaker_label != target_label
            || target_provisional_human_id.is_some_and(|expected| {
                segment
                    .provisional_speaker
                    .as_ref()
                    .and_then(|provisional| provisional.human_id.as_deref())
                    != expected
            })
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

/// Only expand an unnumbered `Apply to all` assignment into unselected transcripts
/// when there is independent identity evidence: an already-assigned person or a matching
/// non-anonymous local/identified `DirectMic` channel. Unidentified remote, mixed-channel,
/// external-import, and imported-anonymous turns stay within their selected transcript(s)
/// so separate calls or imported anonymous speakers do not overwrite each other.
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

/// Collects the word IDs in `transcript_words` belonging to every rendered segment
/// that shares the target segment's `SegmentKey`, rendered `speaker_label`, and provisional
/// speaker identity.
pub(crate) fn same_speaker_word_ids_in_transcript(
    rendered: &[RenderedTranscriptSegment],
    transcript_words: &std::collections::HashSet<&str>,
    anchor: &str,
    fallback_key: &anlg_transcript::SegmentKey,
    fallback_label: &str,
) -> Vec<String> {
    let (target_key, target_label, target_provisional_human_id) =
        resolved_speaker_target(rendered, anchor, fallback_key, fallback_label);
    matching_speaker_word_ids(
        rendered,
        transcript_words,
        target_key,
        target_label,
        target_provisional_human_id,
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
    }
    snapshot.hints.push(json!({"id": id, "word_id": assignment.anchor, "type": "user_speaker_assignment", "value": value.to_string()}));
    Ok(())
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
    fn edited_segment_text_maps_tokens_onto_words_in_order() {
        let word = |id: &str, text: &str| Word {
            id: id.into(),
            text: text.into(),
            start_ms: 0,
            end_ms: 0,
            channel: 0,
            extra: Default::default(),
        };
        let mut words = vec![
            word("a", "Hello"),
            word("b", " there"),
            word("c", " friend"),
            word("x", "kept"),
        ];
        let ids = ["a", "b", "c"].map(String::from);
        segment_text(&mut words, &ids, "Hi there  my good friend");
        let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Hi", "there", "my good friend", "kept"]);
        segment_text(&mut words, &ids, "Bye");
        let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Bye", "", "", "kept"]);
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

        // Reassigning Alice to Bob with previous_human propagates across both transcripts.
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

        // Once t2 explicitly shares Alice's identity, renaming Alice with previous_human
        // still propagates across both transcripts while leaving unrelated turns intact.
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

        // Switching to a contact with a blank/whitespace name falls back to "You".
        ops::submit(&runtime, Write::SetSelfHuman(Some("blank".into())))
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(labels().await, ["You", "Speaker 1"]);

        // Renaming the marked contact to a non-empty name updates rendering; clearing reverts.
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

        // Shared microphone capture context keeps channel 0 anonymous even when "This is me" is set.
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

        // With "This is me" cleared, both imported Anonymous and local Inherit render "You".
        assert_eq!(label_for("a1").await, "You");
        assert_eq!(label_for("a2").await, "You");
        assert_eq!(label_for("l1").await, "You");
        assert_eq!(label_for("l2").await, "You");

        let direct_mic_key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };

        // Local Apply to all fans out across local Inherit transcripts while excluding imported Anonymous.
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

        // Adding another local Inherit transcript and applying to all on the imported Anonymous
        // transcript must update all matching turns in t_anon without touching the local transcript.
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
