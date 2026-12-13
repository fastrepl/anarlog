//! Local user ("This is me") speaker identity and GPUI transcript rendering helper.

use std::collections::{HashMap, HashSet};

use anlg_transcript::{
    ChannelProfile, ProvisionalSpeakerLabel, RenderTranscriptHuman, RenderTranscriptInput,
    RenderTranscriptRequest, RenderedTranscriptSegment, SpeakerContext, SpeakerResolutionReason,
};
use desktop_runtime::{Result, Services};
use serde_json::{Value, json};
use sqlx::SqliteConnection;

use super::model::failure;

pub const SELF_HUMAN_ID_SETTING_KEY: &str = "self_human_id";
pub const DEFAULT_SELF_LABEL: &str = "You";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelfIdentity {
    pub human_id: Option<String>,
    pub name: Option<String>,
}

impl SelfIdentity {
    pub fn from_human(human_id: Option<String>, name: Option<&str>) -> Self {
        let human_id = human_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        let name = human_id.as_ref().and_then(|_| {
            name.map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
        Self { human_id, name }
    }

    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(DEFAULT_SELF_LABEL)
    }

    pub fn render_human(&self) -> Option<RenderTranscriptHuman> {
        let human_id = self.human_id.as_ref()?;
        Some(RenderTranscriptHuman {
            human_id: human_id.clone(),
            name: self.name.clone().unwrap_or_default(),
        })
    }
}

/// How transcript and meeting screens name the local user: "<Name> (you)", or "You" while no
/// name is known. Stored speaker labels and exports keep the bare name.
pub fn self_display_label(name: Option<&str>, cx: &gpui::App) -> String {
    self_display_label_for(crate::i18n::current_locale(cx), name)
}

/// [`self_display_label`] in `locale`.
pub fn self_display_label_for(locale: &str, name: Option<&str>) -> String {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => crate::i18n::tf_for(locale, "{name} (you)", &[("name", name)]),
        None => crate::i18n::t_static(locale, DEFAULT_SELF_LABEL).to_owned(),
    }
}

/// The stored transcript inferred that the microphone owner spoke this unassigned segment.
pub fn owns_microphone(segment: &RenderedTranscriptSegment) -> bool {
    segment.provisional_speaker.as_ref().is_some_and(|speaker| {
        matches!(
            speaker.reason,
            SpeakerResolutionReason::PersonalMicrophone
                | SpeakerResolutionReason::VirtualMeetingMicrophone
        )
    })
}

pub fn parse_self_human_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::String(id)) => {
            let id = id.trim();
            (!id.is_empty()).then(|| id.to_owned())
        }
        Ok(_) => None,
        Err(_) => Some(trimmed.to_owned()),
    }
}

pub fn encode_self_human_id(id: &str) -> Result<String> {
    serde_json::to_string(id.trim()).map_err(failure)
}

pub fn parse_speaker_context(metadata_json: Option<&str>) -> Option<SpeakerContext> {
    let metadata = metadata_json.filter(|raw| !raw.trim().is_empty())?;
    let value = serde_json::from_str::<Value>(metadata).ok()?;
    let context = SpeakerContext::from_stored_value(value.get("speaker_context")?);
    (!context.is_empty()).then_some(context)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TranscriptSelfOverride {
    /// Inherit the current profile/session `"This is me"` identity.
    #[default]
    Inherit,
    /// Explicitly unnamed microphone speaker (`"You"`), overriding any local `"This is me"`.
    Anonymous,
    /// Explicit per-transcript microphone speaker contact id.
    Human(String),
}

pub fn parse_metadata_self_override(metadata_json: Option<&str>) -> TranscriptSelfOverride {
    let Some(metadata) = metadata_json.filter(|raw| !raw.trim().is_empty()) else {
        return TranscriptSelfOverride::Inherit;
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(metadata) else {
        return TranscriptSelfOverride::Inherit;
    };
    match object.get(SELF_HUMAN_ID_SETTING_KEY) {
        None => TranscriptSelfOverride::Inherit,
        Some(Value::Null) => TranscriptSelfOverride::Anonymous,
        Some(Value::String(id)) => {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                TranscriptSelfOverride::Anonymous
            } else {
                TranscriptSelfOverride::Human(trimmed.to_owned())
            }
        }
        Some(_) => TranscriptSelfOverride::Inherit,
    }
}

pub fn parse_metadata_self_human_id(metadata_json: Option<&str>) -> Option<String> {
    match parse_metadata_self_override(metadata_json) {
        TranscriptSelfOverride::Human(id) => Some(id),
        TranscriptSelfOverride::Inherit | TranscriptSelfOverride::Anonymous => None,
    }
}

pub fn with_metadata_self_human_id(
    metadata_json: Option<&str>,
    self_human_id: Option<&str>,
) -> Result<String> {
    let self_human_id = self_human_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("");
    let mut object = match metadata_json.filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    object.insert(SELF_HUMAN_ID_SETTING_KEY.to_owned(), json!(self_human_id));
    serde_json::to_string(&Value::Object(object)).map_err(failure)
}

pub fn without_metadata_self_human_id(metadata_json: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = metadata_json.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(raw) else {
        return Ok(None);
    };
    if object.remove(SELF_HUMAN_ID_SETTING_KEY).is_none() {
        return Ok(None);
    }
    serde_json::to_string(&Value::Object(object))
        .map(Some)
        .map_err(failure)
}

pub fn remap_metadata_self_human_id(
    metadata_json: &str,
    from_id: &str,
    to_id: &str,
) -> Result<Option<String>> {
    let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(metadata_json) else {
        return Ok(None);
    };
    if object
        .get(SELF_HUMAN_ID_SETTING_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        != Some(from_id)
    {
        return Ok(None);
    }
    object.insert(SELF_HUMAN_ID_SETTING_KEY.to_owned(), json!(to_id));
    serde_json::to_string(&Value::Object(object))
        .map(Some)
        .map_err(failure)
}

pub fn is_imported_source(source: Option<&str>) -> bool {
    matches!(source, Some("import" | "subtitle_import"))
}

pub async fn load_human_identity(services: &Services, human_id: String) -> Result<SelfIdentity> {
    let humans = services
        .executor
        .execute(
            "SELECT name FROM humans WHERE id = ? AND deleted_at IS NULL LIMIT 1".into(),
            vec![json!(human_id)],
        )
        .await
        .map_err(failure)?;
    let Some(human) = humans.first() else {
        return Ok(SelfIdentity::default());
    };
    Ok(SelfIdentity::from_human(
        Some(human_id),
        human["name"].as_str(),
    ))
}

pub async fn load_self_identity(services: &Services) -> Result<SelfIdentity> {
    let rows = services
        .executor
        .execute(
            "SELECT value_json FROM app_settings WHERE id = ? LIMIT 1".into(),
            vec![json!(SELF_HUMAN_ID_SETTING_KEY)],
        )
        .await
        .map_err(failure)?;
    let Some(human_id) = rows
        .first()
        .and_then(|row| row["value_json"].as_str())
        .and_then(parse_self_human_id)
    else {
        return Ok(SelfIdentity::default());
    };
    load_human_identity(services, human_id).await
}

/// Resolves the microphone speaker identity for a single transcript row: if the transcript
/// recorded a per-transcript `self_human_id` in `metadata_json` (for example from a canonical
/// import), preserve that identity instead of substituting the local profile's global
/// `"This is me"` setting.
pub async fn load_transcript_self_identity(
    services: &Services,
    metadata_json: Option<&str>,
) -> Result<SelfIdentity> {
    match parse_metadata_self_override(metadata_json) {
        TranscriptSelfOverride::Human(human_id) => load_human_identity(services, human_id).await,
        TranscriptSelfOverride::Anonymous => Ok(SelfIdentity::default()),
        TranscriptSelfOverride::Inherit => load_self_identity(services).await,
    }
}

pub async fn load_session_speaker_context(
    services: &Services,
    session_id: &str,
) -> Result<Option<SpeakerContext>> {
    let rows = services
        .executor
        .execute(
            "SELECT metadata_json FROM sessions WHERE id = ? AND deleted_at IS NULL LIMIT 1".into(),
            vec![json!(session_id)],
        )
        .await
        .map_err(failure)?;
    Ok(rows
        .first()
        .and_then(|row| parse_speaker_context(row["metadata_json"].as_str())))
}

pub async fn set_self_human_id(conn: &mut SqliteConnection, id: &str, now: &str) -> Result<()> {
    let id = id.trim();
    if id.is_empty() {
        return clear_self_human_id(conn).await;
    }
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM humans WHERE id = ? AND deleted_at IS NULL LIMIT 1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
    if exists.is_none() {
        return clear_self_human_id(conn).await;
    }
    let encoded = encode_self_human_id(id)?;
    sqlx::query(
        "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
    )
    .bind(SELF_HUMAN_ID_SETTING_KEY)
    .bind(encoded)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(failure)?;
    Ok(())
}

pub async fn clear_self_human_id(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query("DELETE FROM app_settings WHERE id = ?")
        .bind(SELF_HUMAN_ID_SETTING_KEY)
        .execute(&mut *conn)
        .await
        .map_err(failure)?;
    Ok(())
}

pub async fn clear_self_human_id_if_matches(
    conn: &mut SqliteConnection,
    human_id: &str,
) -> Result<()> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ? LIMIT 1")
            .bind(SELF_HUMAN_ID_SETTING_KEY)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
    if current.as_deref().and_then(parse_self_human_id).as_deref() == Some(human_id) {
        clear_self_human_id(conn).await?;
    }
    Ok(())
}

pub async fn remap_self_human_id_if_matches(
    conn: &mut SqliteConnection,
    from_id: &str,
    to_id: &str,
    now: &str,
) -> Result<()> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT value_json FROM app_settings WHERE id = ? LIMIT 1")
            .bind(SELF_HUMAN_ID_SETTING_KEY)
            .fetch_optional(&mut *conn)
            .await
            .map_err(failure)?;
    if current.as_deref().and_then(parse_self_human_id).as_deref() == Some(from_id) {
        set_self_human_id(conn, to_id, now).await?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct RenderTranscriptEntry {
    pub input: RenderTranscriptInput,
    /// Per-transcript microphone identity override (e.g., from a canonical import).
    /// `Inherit` resolves using the session/profile default `self_human_id`; `Anonymous` keeps
    /// the speaker unnamed (`"You"`) regardless of the local `"This is me"` setting.
    pub self_human_id: TranscriptSelfOverride,
    /// Whether unassigned `DirectMic` turns in this transcript default to self when capture
    /// `speaker_context` has no intervals (`false` for external subtitle/text imports).
    pub default_direct_mic_self: bool,
}

fn renumber_unknown_speakers(segments: &mut [RenderedTranscriptSegment]) {
    let mut unknown = HashMap::new();
    for segment in segments {
        if segment.key.speaker_human_id.is_none() && segment.provisional_speaker.is_none() {
            let next = unknown.len() + 1;
            let number = unknown
                .entry((segment.key.channel, segment.key.speaker_index))
                .or_insert(next);
            segment.speaker_label = format!("Speaker {number}");
        }
    }
}

/// A session participant as transcripts name them: the contact's name, else the name the
/// participant row carries.
pub fn render_participant(
    human_id: &str,
    name: Option<&str>,
    display_name: Option<&str>,
) -> RenderTranscriptHuman {
    let name = [name, display_name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .unwrap_or_default();
    RenderTranscriptHuman {
        human_id: human_id.trim().into(),
        name: name.into(),
    }
}

/// The note's one participant besides the local side: the "This is me" contact and anyone named
/// on a microphone in the user's own recordings. Remote voices nobody assigned default to them;
/// no other participant, several, one without a contact, or a nameless one name nobody.
fn sole_remote_participant<'a>(
    participants: &[RenderTranscriptHuman],
    self_human_id: Option<&str>,
    own_segments: impl IntoIterator<Item = &'a RenderedTranscriptSegment>,
) -> Option<RenderTranscriptHuman> {
    let local: HashSet<&str> = own_segments
        .into_iter()
        .filter(|segment| segment.key.channel == ChannelProfile::DirectMic)
        .flat_map(|segment| {
            [
                segment.key.speaker_human_id.as_deref(),
                segment
                    .provisional_speaker
                    .as_ref()
                    .and_then(|speaker| speaker.human_id.as_deref()),
            ]
        })
        .flatten()
        .chain(self_human_id.map(str::trim))
        .filter(|id| !id.is_empty())
        .collect();
    let mut others = participants
        .iter()
        .filter(|participant| !local.contains(participant.human_id.as_str()));
    let remote = others.next()?;
    if remote.human_id.is_empty() || others.any(|other| other.human_id != remote.human_id) {
        return None;
    }
    let name = remote.name.trim();
    (!name.is_empty()).then(|| RenderTranscriptHuman {
        human_id: remote.human_id.clone(),
        name: name.to_owned(),
    })
}

/// Labels unassigned remote voices with `remote` without storing an assignment, so a speaker
/// assigned by hand keeps their person and another participant removes the default.
fn name_remote_voices<'a>(
    segments: impl IntoIterator<Item = &'a mut RenderedTranscriptSegment>,
    remote: &RenderTranscriptHuman,
) -> bool {
    let mut labeled_any = false;
    for segment in segments {
        if segment.key.channel == ChannelProfile::RemoteParty
            && segment.key.speaker_human_id.is_none()
            && segment.provisional_speaker.is_none()
        {
            segment.speaker_label = remote.name.clone();
            segment.provisional_speaker = Some(ProvisionalSpeakerLabel {
                name: remote.name.clone(),
                human_id: Some(remote.human_id.clone()),
                reason: SpeakerResolutionReason::SoleRemoteParticipant,
            });
            labeled_any = true;
        }
    }
    labeled_any
}

/// Names unassigned remote voices in the user's own recordings, the segments whose words are in
/// `own_words`, after the [`sole_remote_participant`]. Returns that participant and whether any
/// voice took their name.
fn name_sole_remote(
    segments: &mut [RenderedTranscriptSegment],
    participants: &[RenderTranscriptHuman],
    self_human_id: Option<&str>,
    own_words: &HashSet<String>,
) -> (Option<RenderTranscriptHuman>, bool) {
    let is_own = |segment: &RenderedTranscriptSegment| {
        segment
            .words
            .first()
            .and_then(|word| word.id.as_deref())
            .is_some_and(|id| own_words.contains(id))
    };
    let remote = sole_remote_participant(
        participants,
        self_human_id,
        segments.iter().filter(|segment| is_own(segment)),
    );
    let labeled = remote.as_ref().is_some_and(|remote| {
        name_remote_voices(
            segments.iter_mut().filter(|segment| is_own(segment)),
            remote,
        )
    });
    (remote, labeled)
}

fn format_unnamed_explicit_self_assignments(
    segments: &mut [RenderedTranscriptSegment],
    unnamed_self_id: Option<&str>,
) {
    let Some(self_id) = unnamed_self_id else {
        return;
    };
    for segment in segments {
        if segment.key.speaker_human_id.as_deref() == Some(self_id)
            && segment.speaker_label == self_id
        {
            segment.speaker_label = DEFAULT_SELF_LABEL.to_owned();
        }
    }
}

fn render_group_segments(
    mut request: RenderTranscriptRequest,
    default_direct_mic_self: bool,
    explicit_self_human_id: Option<&str>,
) -> (Vec<RenderedTranscriptSegment>, bool) {
    let unnamed_explicit_self_id = explicit_self_human_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter(|id| {
            !request
                .humans
                .iter()
                .find(|human| human.human_id == *id)
                .is_some_and(|human| !human.name.trim().is_empty())
        })
        .map(str::to_owned);

    if !default_direct_mic_self {
        request.self_human_id = None;
        let mut segments = anlg_transcript::render_transcript_segments(request);
        format_unnamed_explicit_self_assignments(
            &mut segments,
            unnamed_explicit_self_id.as_deref(),
        );
        return (segments, false);
    }

    let base_started_at = request
        .transcripts
        .iter()
        .filter_map(|transcript| transcript.started_at)
        .min()
        .unwrap_or(0);
    let speaker_context = request.speaker_context.clone();
    let self_human_id = request
        .self_human_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let self_label = self_human_id
        .as_deref()
        .and_then(|id| {
            request
                .humans
                .iter()
                .find(|human| human.human_id == id)
                .map(|human| human.name.trim())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(DEFAULT_SELF_LABEL)
        .to_owned();

    let mut segments = anlg_transcript::render_transcript_segments(request);
    format_unnamed_explicit_self_assignments(&mut segments, unnamed_explicit_self_id.as_deref());

    let has_intervals = speaker_context
        .as_ref()
        .is_some_and(|context| !context.intervals.is_empty());

    if !has_intervals {
        let mut labeled_any = false;
        for segment in &mut segments {
            if segment.key.channel == ChannelProfile::DirectMic
                && segment.key.speaker_human_id.is_none()
                && segment.provisional_speaker.is_none()
            {
                segment.speaker_label = self_label.clone();
                segment.provisional_speaker = Some(ProvisionalSpeakerLabel {
                    name: self_label.clone(),
                    human_id: self_human_id.clone(),
                    reason: SpeakerResolutionReason::PersonalMicrophone,
                });
                labeled_any = true;
            }
        }
        return (segments, labeled_any);
    }

    if self_human_id.is_none()
        && let Some(context) = speaker_context.as_ref()
    {
        return context.label_unnamed_direct_mic(segments, base_started_at, DEFAULT_SELF_LABEL);
    }

    (segments, false)
}

/// Renders transcript segments across a session whose transcripts may carry distinct per-transcript
/// microphone identities (for example, an imported recording followed by a resumed local recording).
pub fn render_session_transcript_segments(
    entries: Vec<RenderTranscriptEntry>,
    speaker_context: Option<SpeakerContext>,
    participants: &[RenderTranscriptHuman],
    default_self_human_id: Option<String>,
    humans: Vec<RenderTranscriptHuman>,
) -> Vec<RenderedTranscriptSegment> {
    render_session_transcript(
        entries,
        speaker_context,
        participants,
        default_self_human_id,
        humans,
    )
    .0
}

/// [`render_session_transcript_segments`], plus the participant that remote voices nobody
/// assigned in the user's own recordings show as, so live turns can use the same name.
pub fn render_session_transcript(
    entries: Vec<RenderTranscriptEntry>,
    speaker_context: Option<SpeakerContext>,
    participants: &[RenderTranscriptHuman],
    default_self_human_id: Option<String>,
    humans: Vec<RenderTranscriptHuman>,
) -> (
    Vec<RenderedTranscriptSegment>,
    Option<RenderTranscriptHuman>,
) {
    let default_self = default_self_human_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    // A shared microphone carries other people in the room, so the one other participant may
    // not be the remote voice.
    let names_remote = !speaker_context.as_ref().is_some_and(|context| {
        context
            .intervals
            .iter()
            .any(|interval| interval.shared_microphone)
    });
    if entries.is_empty() {
        let remote = names_remote
            .then(|| sole_remote_participant(participants, default_self.as_deref(), []))
            .flatten();
        return (Vec::new(), remote);
    }
    let participant_human_ids: Vec<String> = participants
        .iter()
        .filter(|participant| !participant.human_id.is_empty())
        .map(|participant| participant.human_id.clone())
        .collect();
    // Recorded here by the user: imports carry an explicit microphone identity even when it
    // resolves to the same one.
    let own_words: HashSet<String> = entries
        .iter()
        .filter(|entry| {
            entry.default_direct_mic_self && entry.self_human_id == TranscriptSelfOverride::Inherit
        })
        .flat_map(|entry| entry.input.words.iter().map(|word| word.id.clone()))
        .collect();
    let effective_groups: Vec<(Option<String>, bool)> = entries
        .iter()
        .map(|entry| {
            if !entry.default_direct_mic_self {
                return (None, false);
            }
            let effective_self = match &entry.self_human_id {
                TranscriptSelfOverride::Human(id) => {
                    let trimmed = id.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                TranscriptSelfOverride::Anonymous => None,
                TranscriptSelfOverride::Inherit => default_self.clone(),
            };
            (effective_self, true)
        })
        .collect();

    let mut distinct_groups: Vec<(Option<String>, bool)> = Vec::new();
    for group in &effective_groups {
        if !distinct_groups.contains(group) {
            distinct_groups.push(group.clone());
        }
    }

    if distinct_groups.len() == 1 {
        let (group_self, default_direct_mic_self) = distinct_groups.into_iter().next().unwrap();
        let transcripts = entries.into_iter().map(|entry| entry.input).collect();
        let (mut segments, labeled_self) = render_group_segments(
            RenderTranscriptRequest {
                speaker_context,
                preview: None,
                transcripts,
                participant_human_ids,
                self_human_id: group_self,
                humans,
            },
            default_direct_mic_self,
            default_self.as_deref(),
        );
        let (remote, labeled_remote) = if names_remote {
            name_sole_remote(
                &mut segments,
                participants,
                default_self.as_deref(),
                &own_words,
            )
        } else {
            (None, false)
        };
        if labeled_self || labeled_remote {
            renumber_unknown_speakers(&mut segments);
        }
        return (segments, remote);
    }

    let mut combined = Vec::new();
    for group in distinct_groups {
        let mut group_transcripts = Vec::with_capacity(entries.len());
        for (entry, effective) in entries.iter().zip(&effective_groups) {
            if *effective == group {
                group_transcripts.push(entry.input.clone());
            } else {
                // Keep empty timestamp anchors so `base_started_at` and `transcript_starts`
                // match the full session across groups.
                group_transcripts.push(RenderTranscriptInput {
                    started_at: entry.input.started_at,
                    words: Vec::new(),
                    assignments: Vec::new(),
                });
            }
        }
        let (group_self, default_direct_mic_self) = group;
        let (segments, _) = render_group_segments(
            RenderTranscriptRequest {
                speaker_context: speaker_context.clone(),
                preview: None,
                transcripts: group_transcripts,
                participant_human_ids: participant_human_ids.clone(),
                self_human_id: group_self,
                humans: humans.clone(),
            },
            default_direct_mic_self,
            default_self.as_deref(),
        );
        combined.extend(segments);
    }

    let all_transcripts: Vec<RenderTranscriptInput> =
        entries.into_iter().map(|entry| entry.input).collect();
    let remote = if names_remote {
        name_sole_remote(
            &mut combined,
            participants,
            default_self.as_deref(),
            &own_words,
        )
        .0
    } else {
        None
    };
    anlg_transcript::sort_rendered_transcript_segments(&all_transcripts, &mut combined);
    renumber_unknown_speakers(&mut combined);
    (combined, remote)
}

/// Renders transcript segments for desktop GPUI surfaces and exports.
///
/// Desktop recordings split the user's own microphone (`DirectMic`) from remote audio, so
/// unassigned `DirectMic` turns default to the chosen "This is me" contact (or `"You"`)
/// unless capture `speaker_context` explicitly marks a shared microphone or the transcript
/// came from an external import.
pub fn render_transcript_segments(
    request: RenderTranscriptRequest,
    default_direct_mic_self: bool,
) -> Vec<RenderedTranscriptSegment> {
    let explicit_self_human_id = request.self_human_id.clone();
    let (mut segments, labeled_any) = render_group_segments(
        request,
        default_direct_mic_self,
        explicit_self_human_id.as_deref(),
    );
    if labeled_any {
        renumber_unknown_speakers(&mut segments);
    }
    segments
}

#[cfg(test)]
mod tests {
    use anlg_transcript::{
        IdentityAssignment, IdentityScope, RenderTranscriptInput, RenderTranscriptWordInput,
        SpeakerContextInterval,
    };

    use super::*;

    fn word(id: &str, text: &str, start_ms: i64, channel: i32) -> RenderTranscriptWordInput {
        RenderTranscriptWordInput {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms: start_ms + 100,
            channel,
            speaker_index: None,
            synthetic_timing: None,
        }
    }

    #[test]
    fn direct_mic_uses_self_name_falls_back_to_you_on_blank_and_renumbers_remote() {
        let make = |self_human_id: Option<&str>, name: &str| {
            render_transcript_segments(
                RenderTranscriptRequest {
                    speaker_context: None,
                    preview: None,
                    transcripts: vec![RenderTranscriptInput {
                        started_at: Some(0),
                        words: vec![word("w1", "Hello", 0, 0), word("w2", "Hi back", 200, 1)],
                        assignments: vec![],
                    }],
                    participant_human_ids: vec![],
                    self_human_id: self_human_id.map(str::to_owned),
                    humans: self_human_id
                        .map(|id| {
                            vec![RenderTranscriptHuman {
                                human_id: id.into(),
                                name: name.into(),
                            }]
                        })
                        .unwrap_or_default(),
                },
                true,
            )
        };

        let named = make(Some("h-me"), "  Jane Doe  ");
        assert_eq!(named[0].speaker_label, "Jane Doe");
        assert_eq!(named[1].speaker_label, "Speaker 1");

        let blank = make(Some("h-me"), "   \t ");
        assert_eq!(blank[0].speaker_label, "You");
        assert_eq!(blank[1].speaker_label, "Speaker 1");

        let unset = make(None, "");
        assert_eq!(unset[0].speaker_label, "You");
        assert_eq!(unset[1].speaker_label, "Speaker 1");
    }

    #[test]
    fn shared_microphone_context_and_imports_do_not_force_self_label() {
        let shared_context = SpeakerContext {
            intervals: vec![SpeakerContextInterval {
                start_ms: 0,
                end_ms: 1_000,
                active_call: false,
                calendar_call: false,
                mic_isolated: Some(false),
                shared_microphone: true,
                title: String::new(),
                self_names: vec![],
                participants: vec![],
            }],
            meetings: vec![],
        };
        let shared = render_transcript_segments(
            RenderTranscriptRequest {
                speaker_context: Some(shared_context),
                preview: None,
                transcripts: vec![RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![word("w1", "Room", 10, 0)],
                    assignments: vec![],
                }],
                participant_human_ids: vec![],
                self_human_id: Some("h-me".into()),
                humans: vec![RenderTranscriptHuman {
                    human_id: "h-me".into(),
                    name: "Jane".into(),
                }],
            },
            true,
        );
        assert_eq!(shared[0].speaker_label, "Speaker 1");

        let imported = render_transcript_segments(
            RenderTranscriptRequest {
                speaker_context: None,
                preview: None,
                transcripts: vec![RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![word("w1", "Imported", 10, 0)],
                    assignments: vec![],
                }],
                participant_human_ids: vec![],
                self_human_id: Some("h-me".into()),
                humans: vec![RenderTranscriptHuman {
                    human_id: "h-me".into(),
                    name: "Jane".into(),
                }],
            },
            false,
        );
        assert_eq!(imported[0].speaker_label, "Speaker 1");
    }

    #[test]
    fn explicit_assignment_overrides_default_self_label() {
        let segments = render_transcript_segments(
            RenderTranscriptRequest {
                speaker_context: None,
                preview: None,
                transcripts: vec![RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![word("w1", "Hello", 0, 0)],
                    assignments: vec![IdentityAssignment {
                        human_id: "h-bob".into(),
                        scope: IdentityScope::Words {
                            word_ids: vec!["w1".into()],
                        },
                    }],
                }],
                participant_human_ids: vec![],
                self_human_id: Some("h-me".into()),
                humans: vec![
                    RenderTranscriptHuman {
                        human_id: "h-me".into(),
                        name: "Jane".into(),
                    },
                    RenderTranscriptHuman {
                        human_id: "h-bob".into(),
                        name: "Bob".into(),
                    },
                ],
            },
            true,
        );
        assert_eq!(segments[0].speaker_label, "Bob");
    }

    #[test]
    fn parse_self_human_id_handles_json_strings_null_and_blank_values() {
        assert_eq!(parse_self_human_id(r#""h-123""#).as_deref(), Some("h-123"));
        assert_eq!(
            parse_self_human_id(r#""  h-123  ""#).as_deref(),
            Some("h-123")
        );
        assert_eq!(parse_self_human_id(r#""""#), None);
        assert_eq!(parse_self_human_id("null"), None);
        assert_eq!(parse_self_human_id("   "), None);
        assert_eq!(parse_self_human_id("plain-id").as_deref(), Some("plain-id"));
    }

    #[test]
    fn per_transcript_self_identity_keeps_imported_and_resumed_mic_speakers_distinct() {
        let entries = || {
            vec![
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(1_000),
                        words: vec![
                            word("w1", "Imported mic.", 0, 0),
                            word("w2", "Imported remote.", 200, 1),
                        ],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Human("h-jane".into()),
                    default_direct_mic_self: true,
                },
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(3_000),
                        words: vec![word("w-anon", "Unnamed imported mic.", 0, 0)],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Anonymous,
                    default_direct_mic_self: true,
                },
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(5_000),
                        words: vec![
                            word("w3", "Resumed mic.", 0, 0),
                            word("w4", "Resumed remote.", 200, 1),
                        ],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Inherit,
                    default_direct_mic_self: true,
                },
            ]
        };
        let humans = vec![
            RenderTranscriptHuman {
                human_id: "h-jane".into(),
                name: "Jane Doe".into(),
            },
            RenderTranscriptHuman {
                human_id: "h-bob".into(),
                name: "Bob Smith".into(),
            },
        ];

        let named = render_session_transcript_segments(
            entries(),
            None,
            &[],
            Some("h-bob".into()),
            humans.clone(),
        );
        let named_labels: Vec<&str> = named.iter().map(|s| s.speaker_label.as_str()).collect();
        let named_starts: Vec<i64> = named.iter().map(|s| s.start_ms).collect();
        assert_eq!(
            named_labels,
            ["Jane Doe", "Speaker 1", "You", "Bob Smith", "Speaker 1"]
        );
        assert_eq!(named_starts, [0, 200, 2_000, 4_000, 4_200]);

        let unnamed = render_session_transcript_segments(entries(), None, &[], None, humans);
        let unnamed_labels: Vec<&str> = unnamed.iter().map(|s| s.speaker_label.as_str()).collect();
        assert_eq!(
            unnamed_labels,
            ["Jane Doe", "Speaker 1", "You", "You", "Speaker 1"]
        );
    }

    #[test]
    fn a_resumed_recording_names_its_remote_voice_after_the_person_an_imported_mic_names() {
        let entries = vec![
            RenderTranscriptEntry {
                input: RenderTranscriptInput {
                    started_at: Some(1_000),
                    words: vec![
                        word("w1", "Imported mic.", 0, 0),
                        word("w2", "Imported remote.", 200, 1),
                    ],
                    assignments: vec![],
                },
                self_human_id: TranscriptSelfOverride::Human("h-jane".into()),
                default_direct_mic_self: true,
            },
            RenderTranscriptEntry {
                input: RenderTranscriptInput {
                    started_at: Some(5_000),
                    words: vec![
                        word("w3", "Resumed mic.", 0, 0),
                        word("w4", "Resumed remote.", 200, 1),
                    ],
                    assignments: vec![],
                },
                self_human_id: TranscriptSelfOverride::Inherit,
                default_direct_mic_self: true,
            },
        ];
        let jane = RenderTranscriptHuman {
            human_id: "h-jane".into(),
            name: "Jane Doe".into(),
        };
        let bob = RenderTranscriptHuman {
            human_id: "h-bob".into(),
            name: "Bob Smith".into(),
        };

        let (segments, remote) = render_session_transcript(
            entries,
            None,
            std::slice::from_ref(&jane),
            Some("h-bob".into()),
            vec![jane.clone(), bob],
        );

        assert_eq!(
            segments
                .iter()
                .map(|s| s.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Jane Doe", "Speaker 1", "Bob Smith", "Jane Doe"]
        );
        assert_eq!(remote, Some(jane));
    }

    #[test]
    fn an_import_keeps_its_remote_voice_numbered_when_its_mic_matches_the_local_identity() {
        let jane = RenderTranscriptHuman {
            human_id: "h-jane".into(),
            name: "Jane Doe".into(),
        };

        let (segments, _) = render_session_transcript(
            vec![
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(1_000),
                        words: vec![
                            word("i1", "Imported mic.", 0, 0),
                            word("i2", "Imported remote.", 200, 1),
                        ],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Anonymous,
                    default_direct_mic_self: true,
                },
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(5_000),
                        words: vec![
                            word("r1", "Resumed mic.", 0, 0),
                            word("r2", "Resumed remote.", 200, 1),
                        ],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Inherit,
                    default_direct_mic_self: true,
                },
            ],
            None,
            std::slice::from_ref(&jane),
            None,
            vec![jane.clone()],
        );

        assert_eq!(
            segments
                .iter()
                .map(|s| s.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["You", "Speaker 1", "You", "Jane Doe"]
        );
    }

    #[test]
    fn a_shared_microphone_keeps_remote_voices_numbered() {
        let context = SpeakerContext {
            intervals: vec![SpeakerContextInterval {
                start_ms: 0,
                end_ms: 1_000,
                active_call: true,
                calendar_call: false,
                mic_isolated: Some(false),
                shared_microphone: true,
                title: String::new(),
                self_names: vec![],
                participants: vec![],
            }],
            meetings: vec![],
        };
        let ana = RenderTranscriptHuman {
            human_id: "h-ana".into(),
            name: "Ana Lima".into(),
        };

        let (segments, remote) = render_session_transcript(
            vec![RenderTranscriptEntry {
                input: RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![word("w1", "Room.", 0, 0), word("w2", "Remote.", 200, 1)],
                    assignments: vec![],
                },
                self_human_id: TranscriptSelfOverride::Inherit,
                default_direct_mic_self: true,
            }],
            Some(context),
            std::slice::from_ref(&ana),
            None,
            vec![ana.clone()],
        );

        assert_eq!(segments[1].speaker_label, "Speaker 2");
        assert_eq!(remote, None);
    }

    #[test]
    fn mixed_identity_session_preserves_synthetic_speech_order() {
        let synthetic_word =
            |id: &str, text: &str, start_ms: i64, channel: i32, chunk: Option<f64>| {
                RenderTranscriptWordInput {
                    id: id.into(),
                    text: text.into(),
                    start_ms,
                    end_ms: start_ms + 200,
                    channel,
                    speaker_index: None,
                    synthetic_timing: Some(anlg_transcript::SyntheticTiming {
                        chunk_start_ms: chunk,
                    }),
                }
            };

        let chunked_imported = RenderTranscriptInput {
            started_at: Some(1_000),
            words: vec![
                synthetic_word("r1", "Remote first.", 0, 1, Some(0.0)),
                synthetic_word("m1", "Mic second.", 400, 0, Some(0.0)),
                synthetic_word("r2", "Remote chunk 2.", 10_000, 1, Some(10_000.0)),
                synthetic_word("m2", "Mic chunk 2.", 10_400, 0, Some(10_000.0)),
            ],
            assignments: vec![],
        };
        let resumed = RenderTranscriptInput {
            started_at: Some(20_000),
            words: vec![word("m3", "Resumed mic.", 0, 0)],
            assignments: vec![],
        };

        let expected_order: Vec<Vec<Option<String>>> =
            anlg_transcript::render_transcript_segments(RenderTranscriptRequest {
                speaker_context: None,
                preview: None,
                transcripts: vec![chunked_imported.clone(), resumed.clone()],
                participant_human_ids: vec![],
                self_human_id: None,
                humans: vec![],
            })
            .into_iter()
            .map(|seg| seg.words.into_iter().map(|w| w.id).collect())
            .collect();

        let rendered = render_session_transcript_segments(
            vec![
                RenderTranscriptEntry {
                    input: chunked_imported,
                    self_human_id: TranscriptSelfOverride::Human("h-jane".into()),
                    default_direct_mic_self: true,
                },
                RenderTranscriptEntry {
                    input: resumed,
                    self_human_id: TranscriptSelfOverride::Inherit,
                    default_direct_mic_self: true,
                },
            ],
            None,
            &[],
            Some("h-bob".into()),
            vec![
                RenderTranscriptHuman {
                    human_id: "h-jane".into(),
                    name: "Jane Doe".into(),
                },
                RenderTranscriptHuman {
                    human_id: "h-bob".into(),
                    name: "Bob Smith".into(),
                },
            ],
        );

        let actual_order: Vec<Vec<Option<String>>> = rendered
            .iter()
            .map(|seg| seg.words.iter().map(|w| w.id.clone()).collect())
            .collect();
        assert_eq!(actual_order, expected_order);
        let labels: Vec<&str> = rendered.iter().map(|s| s.speaker_label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Jane Doe",
                "Speaker 1",
                "Jane Doe",
                "Speaker 1",
                "Bob Smith"
            ]
        );

        // Legacy synthetic (no chunk_start_ms) across mixed identities must also keep mic before
        // remote in the legacy run instead of re-sorting by raw synthetic word timestamps.
        let legacy_imported = RenderTranscriptInput {
            started_at: Some(1_000),
            words: vec![
                synthetic_word("lr1", "Legacy remote.", 0, 1, None),
                synthetic_word("lm1", "Legacy mic.", 400, 0, None),
            ],
            assignments: vec![],
        };
        let legacy_resumed = RenderTranscriptInput {
            started_at: Some(5_000),
            words: vec![word("lm2", "Resumed mic.", 0, 0)],
            assignments: vec![],
        };
        let legacy_rendered = render_session_transcript_segments(
            vec![
                RenderTranscriptEntry {
                    input: legacy_imported,
                    self_human_id: TranscriptSelfOverride::Human("h-jane".into()),
                    default_direct_mic_self: true,
                },
                RenderTranscriptEntry {
                    input: legacy_resumed,
                    self_human_id: TranscriptSelfOverride::Anonymous,
                    default_direct_mic_self: true,
                },
            ],
            None,
            &[],
            Some("h-bob".into()),
            vec![RenderTranscriptHuman {
                human_id: "h-jane".into(),
                name: "Jane Doe".into(),
            }],
        );
        let legacy_word_ids: Vec<&str> = legacy_rendered
            .iter()
            .map(|seg| seg.words[0].id.as_deref().unwrap())
            .collect();
        assert_eq!(legacy_word_ids, ["lm1", "lr1", "lm2"]);
        let legacy_labels: Vec<&str> = legacy_rendered
            .iter()
            .map(|seg| seg.speaker_label.as_str())
            .collect();
        assert_eq!(legacy_labels, ["Jane Doe", "Speaker 1", "You"]);
    }

    #[test]
    fn cleared_self_identity_keeps_non_dominant_guest_mic_voices_anonymous() {
        let context = SpeakerContext {
            intervals: vec![SpeakerContextInterval {
                start_ms: 0,
                end_ms: 10_000,
                active_call: true,
                calendar_call: false,
                mic_isolated: Some(false),
                shared_microphone: false,
                title: String::new(),
                self_names: vec![],
                participants: vec![],
            }],
            meetings: vec![],
        };
        let mut words: Vec<RenderTranscriptWordInput> = (0..9)
            .map(|i| RenderTranscriptWordInput {
                id: format!("o{i}"),
                text: format!("owner{i}"),
                start_ms: i * 100,
                end_ms: i * 100 + 80,
                channel: 0,
                speaker_index: Some(0),
                synthetic_timing: None,
            })
            .collect();
        words.push(RenderTranscriptWordInput {
            id: "g0".into(),
            text: "guest".into(),
            start_ms: 2_000,
            end_ms: 2_100,
            channel: 0,
            speaker_index: Some(1),
            synthetic_timing: None,
        });

        let make_segments = |self_human_id: Option<String>| {
            render_transcript_segments(
                RenderTranscriptRequest {
                    speaker_context: Some(context.clone()),
                    preview: None,
                    transcripts: vec![RenderTranscriptInput {
                        started_at: Some(0),
                        words: words.clone(),
                        assignments: vec![],
                    }],
                    participant_human_ids: vec![],
                    self_human_id,
                    humans: vec![RenderTranscriptHuman {
                        human_id: "h-me".into(),
                        name: "Jane Doe".into(),
                    }],
                },
                true,
            )
        };

        let named = make_segments(Some("h-me".into()));
        assert_eq!(
            named
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Jane Doe", "Speaker 1"]
        );

        let cleared = make_segments(None);
        assert_eq!(
            cleared
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["You", "Speaker 1"]
        );
        assert!(cleared[1].provisional_speaker.is_none());
    }

    #[test]
    fn external_imports_never_inherit_profile_mic_identity_inside_active_call_context() {
        let context = SpeakerContext {
            intervals: vec![SpeakerContextInterval {
                start_ms: 0,
                end_ms: 10_000,
                active_call: true,
                calendar_call: false,
                mic_isolated: Some(true),
                shared_microphone: false,
                title: String::new(),
                self_names: vec![],
                participants: vec![],
            }],
            meetings: vec![],
        };
        let humans = vec![
            RenderTranscriptHuman {
                human_id: "h-me".into(),
                name: "Jane Doe".into(),
            },
            RenderTranscriptHuman {
                human_id: "h-bob".into(),
                name: "Bob Smith".into(),
            },
        ];

        // Imported transcript alone with active-call context must stay anonymous on unassigned
        // words while preserving explicit assignments.
        let import_only = render_session_transcript_segments(
            vec![RenderTranscriptEntry {
                input: RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![
                        word("i1", "Unassigned import.", 100, 0),
                        word("i2", "Assigned import.", 500, 0),
                    ],
                    assignments: vec![IdentityAssignment {
                        human_id: "h-bob".into(),
                        scope: IdentityScope::Words {
                            word_ids: vec!["i2".into()],
                        },
                    }],
                },
                self_human_id: TranscriptSelfOverride::Inherit,
                default_direct_mic_self: false,
            }],
            Some(context.clone()),
            &[],
            Some("h-me".into()),
            humans.clone(),
        );
        assert_eq!(
            import_only
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Speaker 1", "Bob Smith"]
        );

        // Mixed session with both an external import and a local recording inside the same
        // active-call interval must keep the import anonymous while naming the local recording.
        let mixed = render_session_transcript_segments(
            vec![
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(0),
                        words: vec![
                            word("i1", "Subtitle line.", 100, 0),
                            word("i2", "Assigned subtitle.", 500, 0),
                        ],
                        assignments: vec![IdentityAssignment {
                            human_id: "h-bob".into(),
                            scope: IdentityScope::Words {
                                word_ids: vec!["i2".into()],
                            },
                        }],
                    },
                    self_human_id: TranscriptSelfOverride::Inherit,
                    default_direct_mic_self: false,
                },
                RenderTranscriptEntry {
                    input: RenderTranscriptInput {
                        started_at: Some(1_000),
                        words: vec![word("l1", "Local mic.", 100, 0)],
                        assignments: vec![],
                    },
                    self_human_id: TranscriptSelfOverride::Inherit,
                    default_direct_mic_self: true,
                },
            ],
            Some(context),
            &[],
            Some("h-me".into()),
            humans,
        );
        assert_eq!(
            mixed
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Speaker 1", "Bob Smith", "Jane Doe"]
        );
    }

    #[test]
    fn explicit_assignment_to_unnamed_profile_contact_renders_you_without_enabling_import_mic_inference()
     {
        let context = SpeakerContext {
            intervals: vec![SpeakerContextInterval {
                start_ms: 0,
                end_ms: 10_000,
                active_call: true,
                calendar_call: false,
                mic_isolated: Some(true),
                shared_microphone: false,
                title: String::new(),
                self_names: vec![],
                participants: vec![],
            }],
            meetings: vec![],
        };
        let humans = vec![
            RenderTranscriptHuman {
                human_id: "h-me".into(),
                name: "   ".into(),
            },
            RenderTranscriptHuman {
                human_id: "h-other".into(),
                name: "".into(),
            },
        ];

        // External import: unassigned DirectMic stays anonymous, explicit assignment to unnamed
        // profile contact renders "You" instead of raw UUID, while other unnamed contact does not.
        let imported = render_session_transcript_segments(
            vec![RenderTranscriptEntry {
                input: RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![
                        word("i1", "Unassigned import.", 100, 0),
                        word("i2", "Assigned to unnamed me.", 500, 0),
                        word("i3", "Assigned to other unnamed.", 900, 0),
                    ],
                    assignments: vec![
                        IdentityAssignment {
                            human_id: "h-me".into(),
                            scope: IdentityScope::Words {
                                word_ids: vec!["i2".into()],
                            },
                        },
                        IdentityAssignment {
                            human_id: "h-other".into(),
                            scope: IdentityScope::Words {
                                word_ids: vec!["i3".into()],
                            },
                        },
                    ],
                },
                self_human_id: TranscriptSelfOverride::Inherit,
                default_direct_mic_self: false,
            }],
            Some(context.clone()),
            &[],
            Some("h-me".into()),
            humans.clone(),
        );
        assert_eq!(
            imported
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Speaker 1", "You", "h-other"]
        );

        // Single-transcript helper preserves the same split between mic inference and explicit self.
        let single = render_transcript_segments(
            RenderTranscriptRequest {
                speaker_context: Some(context),
                preview: None,
                transcripts: vec![RenderTranscriptInput {
                    started_at: Some(0),
                    words: vec![
                        word("s1", "Unassigned import.", 100, 0),
                        word("s2", "Assigned to unnamed me.", 500, 0),
                    ],
                    assignments: vec![IdentityAssignment {
                        human_id: "h-me".into(),
                        scope: IdentityScope::Words {
                            word_ids: vec!["s2".into()],
                        },
                    }],
                }],
                participant_human_ids: vec![],
                self_human_id: Some("h-me".into()),
                humans,
            },
            false,
        );
        assert_eq!(
            single
                .iter()
                .map(|seg| seg.speaker_label.as_str())
                .collect::<Vec<_>>(),
            ["Speaker 1", "You"]
        );
    }
}
