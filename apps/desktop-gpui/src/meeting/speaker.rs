//! Local user ("This is me") speaker identity and GPUI transcript rendering helper.

use std::collections::HashMap;

use anlg_transcript::{
    ChannelProfile, ProvisionalSpeakerLabel, RenderTranscriptHuman, RenderTranscriptRequest,
    RenderedTranscriptSegment, SpeakerContext, SpeakerResolutionReason,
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

pub fn parse_session_self_human_id(metadata_json: Option<&str>) -> Option<String> {
    let metadata = metadata_json.filter(|raw| !raw.trim().is_empty())?;
    let value = serde_json::from_str::<Value>(metadata).ok()?;
    value
        .get(SELF_HUMAN_ID_SETTING_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

pub fn with_session_self_human_id(
    metadata_json: Option<&str>,
    self_human_id: &str,
) -> Result<String> {
    let self_human_id = self_human_id.trim();
    let mut object = match metadata_json.filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    if !self_human_id.is_empty() {
        object.insert(SELF_HUMAN_ID_SETTING_KEY.to_owned(), json!(self_human_id));
    }
    serde_json::to_string(&Value::Object(object)).map_err(failure)
}

pub fn is_imported_source(source: Option<&str>) -> bool {
    matches!(source, Some("import" | "subtitle_import"))
}

async fn load_human_identity(services: &Services, human_id: String) -> Result<SelfIdentity> {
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

/// Resolves the microphone speaker identity for a specific session: if the session recorded a
/// meeting-scoped `self_human_id` in `metadata_json` (for example from a canonical import),
/// prefer that identity instead of substituting the local profile's global `"This is me"` setting.
pub async fn load_session_self_identity(
    services: &Services,
    metadata_json: Option<&str>,
) -> Result<SelfIdentity> {
    if let Some(human_id) = parse_session_self_human_id(metadata_json) {
        return load_human_identity(services, human_id).await;
    }
    load_self_identity(services).await
}

pub async fn load_session_self_identity_by_id(
    services: &Services,
    session_id: &str,
) -> Result<SelfIdentity> {
    let rows = services
        .executor
        .execute(
            "SELECT metadata_json FROM sessions WHERE id = ? AND deleted_at IS NULL LIMIT 1".into(),
            vec![json!(session_id)],
        )
        .await
        .map_err(failure)?;
    let metadata_json = rows.first().and_then(|row| row["metadata_json"].as_str());
    load_session_self_identity(services, metadata_json).await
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
    if !default_direct_mic_self {
        return segments;
    }

    let has_intervals = speaker_context
        .as_ref()
        .is_some_and(|context| !context.intervals.is_empty());
    let mut labeled_any = false;

    if !has_intervals {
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
    } else if self_human_id.is_none()
        && let Some(context) = speaker_context.as_ref()
    {
        // When `self_human_id` is unset, `anlg_transcript::SpeakerContext::label_segments`
        // skips DirectMic resolution even inside non-shared personal/call intervals.
        for segment in &mut segments {
            if segment.key.channel != ChannelProfile::DirectMic
                || segment.key.speaker_human_id.is_some()
                || segment.provisional_speaker.is_some()
            {
                continue;
            }
            let start = base_started_at.saturating_add(segment.start_ms);
            let end = base_started_at.saturating_add(segment.end_ms);
            let matching: Vec<_> = context
                .intervals
                .iter()
                .filter(|interval| {
                    interval.start_ms < interval.end_ms
                        && interval.start_ms <= start
                        && end <= interval.end_ms
                })
                .collect();
            if matching.len() == 1 {
                let interval = matching[0];
                if !interval.shared_microphone
                    && (interval.mic_isolated == Some(true)
                        || interval.active_call
                        || interval.calendar_call)
                {
                    let reason = if interval.mic_isolated == Some(true) {
                        SpeakerResolutionReason::PersonalMicrophone
                    } else {
                        SpeakerResolutionReason::VirtualMeetingMicrophone
                    };
                    segment.speaker_label = DEFAULT_SELF_LABEL.to_owned();
                    segment.provisional_speaker = Some(ProvisionalSpeakerLabel {
                        name: DEFAULT_SELF_LABEL.to_owned(),
                        human_id: None,
                        reason,
                    });
                    labeled_any = true;
                }
            }
        }
    }

    if labeled_any {
        let mut unknown = HashMap::new();
        for segment in &mut segments {
            if segment.key.speaker_human_id.is_none() && segment.provisional_speaker.is_none() {
                let next = unknown.len() + 1;
                let number = unknown
                    .entry((segment.key.channel, segment.key.speaker_index))
                    .or_insert(next);
                segment.speaker_label = format!("Speaker {number}");
            }
        }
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
}
