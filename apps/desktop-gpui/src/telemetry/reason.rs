use desktop_runtime::ServiceError;
use serde_json::{Value, json};

use crate::meeting::config::{
    MISSING_API_KEY, MISSING_BASE_URL, NEEDS_SAVED_AUDIO, NO_LOCAL_MODEL_FILE, NO_PROVIDER,
    NVIDIA_ONE_LANGUAGE, PLAN_LAPSED, SIGNED_OUT_CLOUD, Setup,
};
use crate::product::local::models::{MODEL_NOT_DOWNLOADED, NEEDS_APPLE_SILICON};

/// Failures that ask the person to finish setting up a provider, by the message that asks.
const SETUP_CODES: &[(&str, &str)] = &[
    (NO_PROVIDER, "no_provider"),
    (Setup::Provider.message(), "no_provider"),
    (SIGNED_OUT_CLOUD, "signed_out_cloud"),
    (Setup::SignIn.message(), "signed_out_cloud"),
    (PLAN_LAPSED, "plan_lapsed"),
    (Setup::Plan.message(), "plan_lapsed"),
    (MISSING_API_KEY, "missing_api_key"),
    (Setup::ApiKey.message(), "missing_api_key"),
    (NO_LOCAL_MODEL_FILE, "model_not_downloaded"),
    (MODEL_NOT_DOWNLOADED, "model_not_downloaded"),
    (Setup::Model.message(), "model_not_downloaded"),
    (NEEDS_APPLE_SILICON, "model_unavailable"),
    (MISSING_BASE_URL, "missing_base_url"),
    (NVIDIA_ONE_LANGUAGE, "unsupported_language"),
    (NEEDS_SAVED_AUDIO, "needs_saved_audio"),
];

/// Codes for failures that can succeed when tried again without changing anything.
const RETRYABLE_CODES: &[&str] = &[
    "busy",
    "cancelled",
    "conflict",
    "stale",
    "timeout",
    "network",
    "rate_limited",
    "provider_unavailable",
    "stream_interrupted",
    "empty_output",
    "bad_response",
    "transcription_pending",
];

/// The `failure_stage`, `error_code`, `retryable` and `attempt` properties of a failure event,
/// sent once per failed action. A failure that asks the person to finish setup reports
/// `failure_stage` `setup` with the unfinished step; anything else reports `stage` with an
/// enumerated code. `attempt` is 1: no caller retries an action on its own before reporting it.
/// Never the error text, which can hold paths, names or meeting content.
pub fn failure_properties(error: &ServiceError, stage: &'static str) -> [(&'static str, Value); 4] {
    match setup_code(error) {
        Some(code) => failure_code_properties("setup", code),
        None => failure_code_properties(stage, error_code(error)),
    }
}

pub fn failure_properties_text(message: &str, stage: &'static str) -> [(&'static str, Value); 4] {
    match setup_code_text(message) {
        Some(code) => failure_code_properties("setup", code),
        None => failure_code_properties(stage, error_code_text(message)),
    }
}

pub fn failure_code_properties(
    stage: &'static str,
    error_code: &'static str,
) -> [(&'static str, Value); 4] {
    [
        ("failure_stage", json!(stage)),
        ("error_code", json!(error_code)),
        ("retryable", json!(is_retryable(error_code))),
        ("attempt", json!(1)),
    ]
}

/// Whether a failure with this code can succeed when tried again without changing anything.
pub fn is_retryable(error_code: &str) -> bool {
    RETRYABLE_CODES.contains(&error_code)
}

/// How much of a recording's speech its on-device transcript kept, as counts and a ratio only.
/// Empty when the engine reports no windows.
pub fn coverage_properties(
    coverage: Option<anlg_listener2_core::CoverageCounts>,
) -> Vec<(&'static str, Value)> {
    let Some(coverage) = coverage.filter(|coverage| coverage.windows > 0) else {
        return Vec::new();
    };
    vec![
        ("coverage_ratio", json!(coverage.ratio())),
        ("empty_on_speech_windows", json!(coverage.empty_on_speech)),
        ("truncated_windows", json!(coverage.truncated)),
        ("failed_windows", json!(coverage.failed)),
    ]
}

/// The setup step a recording made without transcription is waiting for.
pub fn setup_reason(setup: Setup) -> &'static str {
    setup_code_text(setup.message()).unwrap_or("unknown")
}

fn setup_code(error: &ServiceError) -> Option<&'static str> {
    match error {
        ServiceError::Failed(message) | ServiceError::Unsupported(message) => {
            setup_code_text(message)
        }
        _ => None,
    }
}

fn setup_code_text(message: &str) -> Option<&'static str> {
    SETUP_CODES
        .iter()
        .find(|(text, _)| message.contains(text.trim_end_matches('.')))
        .map(|(_, code)| *code)
}

fn error_code(error: &ServiceError) -> &'static str {
    match error {
        ServiceError::Busy => "busy",
        ServiceError::Closed => "closed",
        ServiceError::Cancelled => "cancelled",
        ServiceError::Conflict => "conflict",
        ServiceError::Unsupported(_) => "unsupported",
        ServiceError::Failed(message) => error_code_text(message),
    }
}

/// The enumerated cause failure events send as `error_code`, read from an error's text so the
/// text never leaves the device. Sentry groups by the same code.
pub(super) fn error_code_text(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if anlg_user_error::is_user_error_text(&text) {
        return "provider_account";
    }
    if let Some(status) = http_status(&text) {
        return match status {
            401 | 403 => "provider_auth",
            402 => "provider_account",
            404 => "not_found",
            408 => "timeout",
            429 => "rate_limited",
            500..=599 => "provider_unavailable",
            _ => "provider_rejected",
        };
    }
    MARKERS
        .iter()
        .find(|(_, markers)| markers.iter().any(|marker| text.contains(marker)))
        .map_or("other", |(code, _)| code)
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
            "could not be established",
            "transport failed",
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
        "output_truncated",
        &["output limit", "stopped before completing"],
    ),
    (
        "bad_response",
        &[
            "malformed",
            "could not be decoded",
            "response is invalid",
            "invalid utf-8",
            "unexpected tool call",
            "reported a stream error",
            "stream limit",
            "incomplete provider tool call",
        ],
    ),
    ("already_recording", &["already active"]),
    ("account_changed", &["belongs to another account"]),
    ("stale", &["no longer current"]),
    ("conflict", &["kept changing"]),
    (
        "sync_not_initialized",
        &[
            "witness is not initialized",
            "initialized from an existing trusted device",
            "initialization requires established encrypted state",
        ],
    ),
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
        "keyring_unavailable",
        &["credential storage", "keychain", "keyring"],
    ),
    ("reauth_required", &["reconnect"]),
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
    ["http ", "status "].into_iter().find_map(|prefix| {
        text.match_indices(prefix).find_map(|(index, _)| {
            let rest = &text[index + prefix.len()..];
            let status = rest.get(..3)?.parse().ok()?;
            (rest.len() == 3 || !rest.as_bytes()[3].is_ascii_digit()).then_some(status)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_and_capture_errors_map_to_enumerated_reasons() {
        let cases = [
            (
                "Provider returned HTTP 401. Reconnect ChatGPT in Settings → AI → Summaries and chat.",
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
            ("Provider returned HTTP 404.", "not_found"),
            (
                "Provider response exceeded its output limit.",
                "output_truncated",
            ),
            (
                "Secure credential storage is locked or unavailable. Unlock it and retry",
                "keyring_unavailable",
            ),
            (
                "Reconnect ChatGPT to resume summaries and chat.",
                "reauth_required",
            ),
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
            (
                "E2EE witness read was rejected with status 401 Unauthorized",
                "provider_auth",
            ),
            (
                "E2EE snapshot status check was rejected with status 503 Service Unavailable",
                "provider_unavailable",
            ),
            (
                "E2EE witness request failed: connection could not be established",
                "network",
            ),
            (
                "E2EE witness request failed: response could not be decoded",
                "bad_response",
            ),
            (
                "Cloud state kept changing; pending edits will retry",
                "conflict",
            ),
            (
                "E2EE freshness witness must be initialized from an existing trusted device",
                "sync_not_initialized",
            ),
            ("/Users/someone/meeting notes.txt is weird", "other"),
        ];
        for (message, code) in cases {
            assert_eq!(error_code_text(message), code, "{message}");
        }
        assert_eq!(error_code(&ServiceError::Conflict), "conflict");
        assert_eq!(
            failure_properties(
                &ServiceError::Failed("Sign in to use Anarlog AI".into()),
                "generation"
            )[1],
            ("error_code", json!("signed_out_cloud"))
        );
        assert_eq!(
            failure_properties(&ServiceError::Failed(PLAN_LAPSED.into()), "capture_start"),
            [
                ("failure_stage", json!("setup")),
                ("error_code", json!("plan_lapsed")),
                ("retryable", json!(false)),
                ("attempt", json!(1)),
            ]
        );
        assert_eq!(
            failure_properties(&Setup::Plan.into(), "capture_start")[..2],
            [
                ("failure_stage", json!("setup")),
                ("error_code", json!("plan_lapsed")),
            ]
        );
        assert_eq!(
            failure_properties_text(
                &format!("Post-stop transcript repair failed: {MODEL_NOT_DOWNLOADED}"),
                "repair"
            )[1],
            ("error_code", json!("model_not_downloaded"))
        );
        assert_eq!(
            failure_properties(&ServiceError::Busy, "generation"),
            [
                ("failure_stage", json!("generation")),
                ("error_code", json!("busy")),
                ("retryable", json!(true)),
                ("attempt", json!(1)),
            ]
        );
        assert_eq!(
            failure_properties_text("Provider returned HTTP 401.", "provider")[2],
            ("retryable", json!(false))
        );
        assert_eq!(
            error_code(&ServiceError::Unsupported("x".into())),
            "unsupported"
        );
    }
}
