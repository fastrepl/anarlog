//! Every desktop analytics event and the properties it may carry. The analytics client drops any
//! other event or property before sending, and `tracked_events_use_only_allowlisted_properties`
//! fails CI when a call site sends one that isn't listed here. EVENTS.md describes each event.

/// Bumped when an event or property changes meaning; EVENTS.md maps the old names to the new.
pub(super) const SCHEMA_VERSION: u32 = 2;

/// Added by the analytics client to every event.
pub(super) const COMMON: &[&str] = &[
    "$session_id",
    "analytics_schema_version",
    "app_identifier",
    "app_shell",
    "app_version",
    "arch",
    "build_channel",
    "bundle_id",
    "cpu_class",
    "git_hash",
    "is_internal",
    "locale",
    "os",
    "os_version",
    "plan",
    "ram_gb_bucket",
    "surface",
];

/// Person properties the app sets with `$set` and `$identify`.
pub(super) const PERSON: &[&str] = &[
    "account_created_date",
    "app_shell",
    "app_version",
    "current_llm_model",
    "current_llm_provider",
    "current_stt_model",
    "current_stt_provider",
    "has_configured_ai",
    "is_internal",
    "is_signed_up",
    "os_version",
    "plan",
    "platform",
    "spoken_languages",
    "trial_end_date",
];

pub(super) const EVENTS: &[(&str, &[&str])] = &[
    ("ai_provider_configured", &["provider", "type"]),
    ("app_exit_requested", &[]),
    ("app_first_opened", &["first_open_marker"]),
    ("app_opened", &[]),
    ("app_started", &["app_start_ms"]),
    (
        "auth_failed",
        &[
            "entry_point",
            "method",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("auth_started", &["entry_point", "method"]),
    (
        "chat_response_failed",
        &[
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("cloud_sync_completed", &["trigger", "sync_duration_ms"]),
    ("cloud_sync_conflict", &["operation", "resource_type"]),
    ("cloud_sync_disabled", &["entry_point"]),
    ("cloud_sync_enabled", &["entry_point"]),
    (
        "cloud_sync_failed",
        &[
            "trigger",
            "sync_duration_ms",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("collapsed_confirm", &[]),
    ("collapsed_timeout", &[]),
    ("contact_created", &["entry_point", "has_email"]),
    ("contact_merged", &["entry_point"]),
    (
        "dictation_completed",
        &[
            "delivery",
            "insert_ms",
            "refine_ms",
            "refined",
            "source",
            "stop_to_text_ms",
            "surface",
            "transcript_ms",
        ],
    ),
    (
        "dictionary_updated",
        &[
            "added_count",
            "edited_count",
            "operation",
            "removed_count",
            "term_count",
        ],
    ),
    ("dismiss", &[]),
    (
        "enhancement_failed",
        &[
            "is_auto",
            "llm_provider",
            "summary_latency_ms",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("expanded_accept", &[]),
    ("file_uploaded", &["file_type", "token_count"]),
    ("first_summary_viewed", &[]),
    ("footer_action", &[]),
    ("github_star_prompt_clicked", &[]),
    ("github_star_prompt_dismissed", &[]),
    ("github_star_prompt_shown", &[]),
    ("meeting_note_completed", &[]),
    ("message_sent", &[]),
    ("note_created", &["has_event_id"]),
    ("note_edited", &["has_content"]),
    (
        "note_enhanced",
        &[
            "is_auto",
            "llm_model",
            "llm_provider",
            "summary_latency_ms",
            "used_template",
        ],
    ),
    (
        "notification_actioned",
        &["action", "option_index", "source_type"],
    ),
    ("notification_dismissed", &["source_type"]),
    (
        "notification_shown",
        &["has_options", "is_persistent", "source_type"],
    ),
    ("notification_timed_out", &["source_type"]),
    ("onboarding_completed", &[]),
    ("onboarding_login_skipped", &["choice"]),
    ("onboarding_step_completed", &["step", "platform"]),
    ("onboarding_step_skipped", &["step", "platform"]),
    ("onboarding_step_viewed", &["step", "platform"]),
    ("option_selected", &[]),
    ("participant_assigned", &["assignment_scope", "word_count"]),
    ("paywall_viewed", &["entry_point", "feature"]),
    (
        "permission_requested",
        &["action", "entry_point", "permission", "previous_status"],
    ),
    (
        "permission_resolved",
        &["entry_point", "permission", "status"],
    ),
    ("recording_completed", &[]),
    (
        "recording_failed",
        &[
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("recording_started", &["provider"]),
    ("referral_link_copied", &["surface"]),
    ("referral_nudge_clicked", &["reminder_threshold", "surface"]),
    ("referral_nudge_shown", &["reminder_threshold", "surface"]),
    ("referral_page_viewed", &["surface"]),
    (
        "search_performed",
        &[
            "entity_types",
            "entry_point",
            "filter_count",
            "latency_ms",
            "outcome",
            "result_count",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    (
        "search_result_opened",
        &["entry_point", "had_query", "result_type"],
    ),
    (
        "session_completed",
        &[
            "completion_reason",
            "duration_seconds",
            "transcription_requested",
        ],
    ),
    ("session_deleted", &["includes_recording"]),
    (
        "session_exported",
        &["format", "include_summary", "include_transcript"],
    ),
    (
        "session_start_failed",
        &[
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    (
        "session_started",
        &[
            "has_calendar_event",
            "stt_model",
            "stt_provider",
            "transcription_mode",
            "setup_reason",
            "start_latency_ms",
        ],
    ),
    ("settings_changed", crate::product::GENERAL_SETTINGS_KEYS),
    ("share_created", &["entry_point"]),
    ("share_invitation_sent", &["capability", "delivery_method"]),
    ("share_link_copied", &["entry_point"]),
    ("share_recap_sent", &["delivery_method", "recipient_count"]),
    ("shared_note_opened", &["access_mode"]),
    ("show_main_window", &[]),
    ("tab_opened", &["view"]),
    ("template_applied", &["entry_point"]),
    (
        "template_created",
        &["entry_point", "section_count", "target_count"],
    ),
    ("template_deleted", &["entry_point"]),
    (
        "title_generation_failed",
        &[
            "is_auto",
            "llm_provider",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    (
        "transcription_completed",
        &[
            "first_transcript_latency_ms",
            "mode",
            "provider",
            "transcription_latency_ms",
            "coverage_ratio",
            "empty_on_speech_windows",
            "truncated_windows",
            "failed_windows",
        ],
    ),
    (
        "transcription_failed",
        &[
            "mode",
            "provider",
            "transcription_latency_ms",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
            "coverage_ratio",
            "empty_on_speech_windows",
            "truncated_windows",
            "failed_windows",
        ],
    ),
    (
        "trial_checkout_started",
        &["period", "source", "target_plan"],
    ),
    (
        "trial_flow_client_error",
        &[
            "stage",
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("trial_flow_skipped", &["reason"]),
    ("trial_offer_kept_personal_email", &[]),
    ("trial_offer_switch_to_work_email", &[]),
    (
        "trial_payment_method_clicked",
        &["days_remaining", "reminder_threshold", "source"],
    ),
    (
        "trial_payment_reminder_shown",
        &["days_remaining", "reminder_threshold"],
    ),
    (
        "update_failed",
        &[
            "failure_stage",
            "error_code",
            "retryable",
            "attempt",
            "sentry_event_id",
        ],
    ),
    ("upgrade_clicked", &["period", "source", "target_plan"]),
    (
        "user_signed_in",
        &[
            "download_landing_path",
            "download_referrer_domain",
            "download_utm_campaign",
            "download_utm_medium",
            "download_utm_source",
        ],
    ),
    ("user_signed_out", &[]),
    ("welcome_meeting_note_completed", &[]),
];

/// The properties `event` may carry besides the common ones, or `None` for an unlisted event.
pub(super) fn allowed(event: &str) -> Option<&'static [&'static str]> {
    EVENTS
        .iter()
        .find(|(name, _)| *name == event)
        .map(|(_, properties)| *properties)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;

    /// The argument list of the call whose opening parenthesis is at `open`.
    fn call_arguments(source: &str, open: usize) -> &str {
        let mut depth = 0;
        let mut in_string = false;
        let mut escaped = false;
        for (index, byte) in source.bytes().enumerate().skip(open) {
            if in_string {
                match byte {
                    _ if escaped => escaped = false,
                    b'\\' => escaped = true,
                    b'"' => in_string = false,
                    _ => {}
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[open + 1..index];
                    }
                }
                _ => {}
            }
        }
        &source[open + 1..]
    }

    /// `"name"` when `text` starts with a string literal.
    fn leading_literal(text: &str) -> Option<&str> {
        let rest = text.trim_start().strip_prefix('"')?;
        rest.find('"').map(|end| &rest[..end])
    }

    /// Keys of the `("key", value)` tuples in a call's arguments.
    fn property_keys(arguments: &str) -> BTreeSet<&str> {
        arguments
            .match_indices('(')
            .filter_map(|(index, _)| {
                let tuple = &arguments[index + 1..];
                let key = leading_literal(tuple)?;
                let after = &tuple[tuple.find(key)? + key.len() + 1..];
                after.trim_start().starts_with(',').then_some(key)
            })
            .filter(|key| {
                !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
            })
            .collect()
    }

    fn rust_sources(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_sources(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    #[test]
    fn tracked_events_use_only_allowlisted_properties() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&root, &mut files);
        let mut unlisted = Vec::new();
        let mut checked = 0;
        for file in files
            .iter()
            .filter(|file| !file.ends_with("telemetry/schema.rs"))
        {
            let source = std::fs::read_to_string(file).unwrap();
            for call in ["telemetry::track(", "track_step_event("] {
                for (index, _) in source.match_indices(call) {
                    let arguments = call_arguments(&source, index + call.len() - 1);
                    let Some(event) = leading_literal(arguments) else {
                        continue;
                    };
                    checked += 1;
                    let place = format!(
                        "{}:{}",
                        file.strip_prefix(&root).unwrap().display(),
                        source[..index].lines().count()
                    );
                    let Some(allowed) = allowed(event) else {
                        unlisted.push(format!("{place}: event {event}"));
                        continue;
                    };
                    for key in property_keys(arguments) {
                        if key != event && !allowed.contains(&key) && !COMMON.contains(&key) {
                            unlisted.push(format!("{place}: {event}.{key}"));
                        }
                    }
                }
            }
        }
        assert!(checked > 100, "found only {checked} tracked events");
        assert!(
            unlisted.is_empty(),
            "add these to telemetry/schema.rs and EVENTS.md, or stop sending them:\n{}",
            unlisted.join("\n")
        );
    }
}
