use desktop_runtime::ServiceError;
use serde_json::{Value, json};

use crate::meeting::config::{
    MISSING_API_KEY, MISSING_BASE_URL, NEEDS_SAVED_AUDIO, NO_LOCAL_MODEL_FILE, NO_PROVIDER,
    NVIDIA_ONE_LANGUAGE, PLAN_LAPSED, SIGNED_OUT_CLOUD,
};
use crate::product::local::models::{MODEL_NOT_DOWNLOADED, NEEDS_APPLE_SILICON};

/// Failures that ask the person to finish setting up a provider, by the message that asks.
const SETUP_REASONS: &[(&str, &str)] = &[
    (NO_PROVIDER, "no_provider"),
    (SIGNED_OUT_CLOUD, "signed_out_cloud"),
    (PLAN_LAPSED, "plan_lapsed"),
    (MISSING_API_KEY, "missing_api_key"),
    (NO_LOCAL_MODEL_FILE, "model_not_downloaded"),
    (MODEL_NOT_DOWNLOADED, "model_not_downloaded"),
    (NEEDS_APPLE_SILICON, "model_unavailable"),
    (MISSING_BASE_URL, "missing_base_url"),
    (NVIDIA_ONE_LANGUAGE, "unsupported_language"),
    (NEEDS_SAVED_AUDIO, "needs_saved_audio"),
];

/// The `failure_type` and `reason` properties of a failure event: `setup_required` with the
/// unfinished setup step, or `error_type` with an enumerated error reason. Never the error text,
/// which can hold paths, names or meeting content.
pub fn failure_properties(
    error: &ServiceError,
    error_type: &'static str,
) -> [(&'static str, Value); 2] {
    properties(setup_reason(error), error_type, || error_reason(error))
}

pub fn failure_properties_text(
    message: &str,
    error_type: &'static str,
) -> [(&'static str, Value); 2] {
    properties(setup_reason_text(message), error_type, || {
        error_reason_text(message)
    })
}

fn properties(
    setup: Option<&'static str>,
    error_type: &'static str,
    reason: impl FnOnce() -> &'static str,
) -> [(&'static str, Value); 2] {
    match setup {
        Some(reason) => [
            ("failure_type", json!("setup_required")),
            ("reason", json!(reason)),
        ],
        None => [
            ("failure_type", json!(error_type)),
            ("reason", json!(reason())),
        ],
    }
}

fn setup_reason(error: &ServiceError) -> Option<&'static str> {
    match error {
        ServiceError::Failed(message) | ServiceError::Unsupported(message) => {
            setup_reason_text(message)
        }
        _ => None,
    }
}

fn setup_reason_text(message: &str) -> Option<&'static str> {
    SETUP_REASONS
        .iter()
        .find(|(text, _)| message.contains(text.trim_end_matches('.')))
        .map(|(_, reason)| *reason)
}

fn error_reason(error: &ServiceError) -> &'static str {
    match error {
        ServiceError::Busy => "busy",
        ServiceError::Closed => "closed",
        ServiceError::Cancelled => "cancelled",
        ServiceError::Conflict => "conflict",
        ServiceError::Unsupported(_) => "unsupported",
        ServiceError::Failed(message) => error_reason_text(message),
    }
}

fn error_reason_text(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if anlg_user_error::is_user_error_text(&text) {
        return "provider_account";
    }
    if let Some(status) = http_status(&text) {
        return match status {
            401 | 403 => "provider_auth",
            402 => "provider_account",
            408 => "timeout",
            429 => "rate_limited",
            500..=599 => "provider_unavailable",
            _ => "provider_rejected",
        };
    }
    MARKERS
        .iter()
        .find(|(_, markers)| markers.iter().any(|marker| text.contains(marker)))
        .map_or("other", |(reason, _)| reason)
}

const MARKERS: &[(&str, &[&str])] = &[
    ("timeout", &["timed out", "timeout", "stalled"]),
    (
        "network",
        &[
            "connection failed",
            "error sending request",
            "dns error",
            "connection refused",
            "connection reset",
            "network",
        ],
    ),
    (
        "stream_interrupted",
        &[
            "stream interrupted",
            "ended before completion",
            "did not complete",
        ],
    ),
    (
        "input_too_large",
        &[
            "exceeds the bounded",
            "exceeds context limit",
            "exceeds safe stream bounds",
        ],
    ),
    ("empty_output", &["returned no content"]),
    (
        "bad_response",
        &[
            "malformed",
            "invalid utf-8",
            "unexpected tool call",
            "reported a stream error",
            "output limit",
            "stream limit",
            "incomplete provider tool call",
        ],
    ),
    ("already_recording", &["already active"]),
    ("account_changed", &["belongs to another account"]),
    ("stale", &["no longer current"]),
    ("session_unavailable", &["missing or locked"]),
    (
        "audio_unavailable",
        &[
            "audio_capture_unavailable",
            "audio_mic_unavailable",
            "audio_speaker_unavailable",
        ],
    ),
    ("transcript_incomplete", &["incomplete"]),
    (
        "transcription_pending",
        &["still waiting for transcription"],
    ),
    ("permission_denied", &["permission"]),
    ("recovery_key_unavailable", &["recovery key"]),
    (
        "storage",
        &[
            "audio_storage_unavailable",
            "audio_disk_low",
            "no space left",
            "disk full",
            "read-only file system",
            "database",
            "os error",
        ],
    ),
];

fn http_status(text: &str) -> Option<u16> {
    let rest = &text[text.find("http ")? + 5..];
    let digits = rest.get(..3)?;
    let status = digits.parse().ok()?;
    (rest.len() == 3 || !rest.as_bytes()[3].is_ascii_digit()).then_some(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_and_capture_errors_map_to_enumerated_reasons() {
        let cases = [
            (
                "Provider returned HTTP 401. Reconnect ChatGPT in Settings → Intelligence.",
                "provider_auth",
            ),
            ("Provider returned HTTP 429.", "rate_limited"),
            ("Provider returned HTTP 503.", "provider_unavailable"),
            ("Provider returned HTTP 400.", "provider_rejected"),
            ("Incorrect API key provided", "provider_account"),
            ("Provider connection timed out.", "timeout"),
            ("Provider stream stalled.", "timeout"),
            ("Provider connection failed.", "network"),
            (
                "Provider stream ended before completion.",
                "stream_interrupted",
            ),
            (
                "Summary context exceeds the bounded provider input.",
                "input_too_large",
            ),
            (
                "Summary provider returned no content; existing summary preserved.",
                "empty_output",
            ),
            ("Malformed provider event.", "bad_response"),
            ("another recording is already active", "already_recording"),
            (
                "this recording belongs to another account",
                "account_changed",
            ),
            ("audio_mic_unavailable: device lost", "audio_unavailable"),
            (
                "Recording incomplete; audio recovery is required.",
                "transcript_incomplete",
            ),
            ("No space left on device (os error 28)", "storage"),
            ("Permission denied (os error 13)", "permission_denied"),
            ("/Users/someone/meeting notes.txt is weird", "other"),
        ];
        for (message, reason) in cases {
            assert_eq!(error_reason_text(message), reason, "{message}");
        }
        assert_eq!(error_reason(&ServiceError::Conflict), "conflict");
        assert_eq!(
            failure_properties(
                &ServiceError::Failed("Sign in to use Anarlog AI".into()),
                "summary_error"
            )[1],
            ("reason", json!("signed_out_cloud"))
        );
        assert_eq!(
            failure_properties(&ServiceError::Failed(PLAN_LAPSED.into()), "capture_error"),
            [
                ("failure_type", json!("setup_required")),
                ("reason", json!("plan_lapsed")),
            ]
        );
        assert_eq!(
            failure_properties_text(
                &format!("Post-stop transcript repair failed: {MODEL_NOT_DOWNLOADED}"),
                "transcription_error"
            )[1],
            ("reason", json!("model_not_downloaded"))
        );
        assert_eq!(
            failure_properties(&ServiceError::Busy, "summary_error"),
            [
                ("failure_type", json!("summary_error")),
                ("reason", json!("busy")),
            ]
        );
        assert_eq!(
            error_reason(&ServiceError::Unsupported("x".into())),
            "unsupported"
        );
    }
}
