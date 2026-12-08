# Desktop analytics events

`schema.rs` is the source of truth: the analytics client drops any event or property it doesn't list, and `tracked_events_use_only_allowlisted_properties` fails CI when a call site sends an unlisted one. Update this file in the same change.

Events go to PostHog only while "Share usage data" is on. Nothing here carries transcript, note or audio content, meeting titles, participant names, emails, file paths or raw error text.

## Identity

- Signed in: events and `$set` use the account's user id (Supabase `auth.users.id`) as `distinct_id` as soon as the local sign-in is known. `$identify` sets the person properties below, and links the install id as `$anon_distinct_id` only when that id isn't linked to another account.
- Signed out: events use a random install id kept in app data, never derived from the machine. Signing out, including from the CLI while the app is closed, replaces it, so later signed-out events don't join the previous account.
- `account` group: keyed by the user id, with `plan`, `created_at` and `trial_end_date`.

## Properties on every event

| Property | Meaning |
| --- | --- |
| `analytics_schema_version` | `2` from this schema on; `1` before |
| `is_internal` | Team account (fastrepl.com, hyprnote.com, anarlog.so), Dev or Staging build, or CI run |
| `surface`, `app_shell` | `desktop`, `gpui` |
| `app_version`, `git_hash`, `app_identifier`, `bundle_id` | Build |
| `os`, `arch` | Platform |
| `$session_id` | PostHog session; rotates after 30 minutes idle or 24 hours |

## Person properties

`is_signed_up`, `is_internal`, `plan` (`free`, `lite`, `trial`, `pro`, `enterprise`), `account_created_date`, `trial_end_date`, `has_configured_ai`, `app_version`, `app_shell`, `platform`, `os_version`, `spoken_languages`, `current_stt_provider`, `current_stt_model`, `current_llm_provider`, `current_llm_model`. The analytics client builds `$set` itself; an event can't carry its own.

## Failure properties

Every failure event (`session_start_failed`, `recording_failed`, `transcription_failed`, `enhancement_failed`, `chat_response_failed`, `cloud_sync_failed`, `auth_failed`, `trial_flow_client_error`, `search_performed` with `outcome: failed`, `update_failed`) carries:

| Property | Meaning |
| --- | --- |
| `failure_stage` | `setup` when the person must finish setting up a provider; otherwise the step that failed (`capture_start`, `start`, `recording`, `finalize`, `generation`, `provider`, `persist`, `sync`, `download`, `install`, ...) |
| `error_code` | Enumerated cause. Setup: `no_provider`, `signed_out_cloud`, `plan_lapsed`, `missing_api_key`, `model_not_downloaded`, `model_unavailable`, `missing_base_url`, `unsupported_language`, `needs_saved_audio`. Errors: `provider_auth`, `provider_account`, `not_found`, `reauth_required`, `rate_limited`, `provider_unavailable`, `provider_rejected`, `timeout`, `network`, `stream_interrupted`, `input_too_large`, `empty_output`, `output_truncated`, `bad_response`, `keyring_unavailable`, `storage`, `permission_denied`, `other`, and the rest listed in `telemetry/reason.rs` |
| `retryable` | Trying again unchanged can succeed |
| `attempt` | Attempts made in the failed action; each failed action is reported once, not per retry |
| `sentry_event_id` | The matching Sentry event, when crash reporting is on |

## Events

| Event | Properties | When |
| --- | --- | --- |
| `app_first_opened` | `first_open_marker` | First launch of a new install |
| `app_started`, `app_opened`, `show_main_window`, `app_exit_requested` | | App lifecycle |
| `onboarding_step_viewed`, `onboarding_step_completed`, `onboarding_step_skipped` | `step`, `platform` | Onboarding |
| `onboarding_completed` | | Onboarding |
| `onboarding_login_skipped` | `choice`: `skip`, or `on_device` when on-device AI (Apple Speech and Apple Intelligence) was picked instead of an account | Account step left signed out |
| `auth_started` | `entry_point`, `method` | Sign-in begins |
| `auth_failed` | `entry_point`, `method`, failure properties | Sign-in fails |
| `user_signed_in` | `download_token` (once, consented website download only) | Sign-in completes |
| `user_signed_out` | | Sign-out |
| `permission_requested` | `permission`, `entry_point`, `action`, `previous_status` | macOS permission prompt |
| `permission_resolved` | `permission`, `entry_point`, `status` | Permission answered |
| `ai_provider_configured` | `provider`, `type` | Provider connected |
| `note_created` | `has_event_id` | New note |
| `note_edited` | `has_content` | Note edited |
| `session_started` | `stt_provider`, `stt_model`, `has_calendar_event`, `transcription_mode` (`live`, `batch`, `batch_only_setup_required`), `setup_reason` (record-only starts) | Recording begins |
| `session_start_failed` | failure properties | Recording couldn't start |
| `recording_started` | `provider` | Capture is live |
| `recording_completed` | | Capture stopped normally |
| `recording_failed` | failure properties | Capture failed |
| `session_completed` | `completion_reason`, `duration_seconds`, `transcription_requested` | Session closed |
| `transcription_completed` | `mode`, `provider` | Transcript saved |
| `transcription_failed` | `mode`, `provider`, failure properties | Transcription failed |
| `note_enhanced` | `is_auto`, `llm_provider`, `llm_model`, `used_template` | Summary generated |
| `enhancement_failed` | `is_auto`, `llm_provider`, failure properties | Summary failed |
| `meeting_note_completed` | | A summary or template note was saved |
| `welcome_meeting_note_completed` | | Same, for the onboarding demo note |
| `first_summary_viewed` | | A generated summary or template note is shown for the first time: once per install, never for the onboarding demo note |
| `participant_assigned` | `assignment_scope` (`selection`, `all`, `segment`), `word_count` | Speaker assigned in the transcript |
| `contact_created` | `entry_point`, `has_email` | Contact created |
| `contact_merged` | `entry_point` | Contacts merged |
| `template_applied`, `template_deleted` | `entry_point` | Templates |
| `template_created` | `entry_point`, `section_count`, `target_count` | Templates |
| `message_sent` | | Chat message sent |
| `chat_response_failed` | failure properties | Chat reply failed |
| `search_performed` | `entry_point`, `entity_types`, `filter_count`, `result_count`, `latency_ms`, `outcome`, failure properties when failed | Search |
| `search_result_opened` | `entry_point`, `result_type`, `had_query` | Search result opened |
| `file_uploaded` | `file_type`, `token_count` | File added |
| `dictation_completed` | `source`, `delivery`, `refined`, `surface`, `transcript_ms`, `refine_ms`, `insert_ms`, `stop_to_text_ms` | Dictation inserted |
| `dictionary_updated` | `operation`, `added_count`, `edited_count`, `removed_count`, `term_count` | Custom vocabulary |
| `session_exported` | `format`, `include_summary`, `include_transcript` | Export |
| `session_deleted` | `includes_recording` | Delete |
| `share_created`, `share_link_copied` | `entry_point` | Sharing |
| `share_invitation_sent` | `capability`, `delivery_method` | Sharing |
| `share_recap_sent` | `delivery_method`, `recipient_count` | Sharing |
| `shared_note_opened` | `access_mode` | Sharing |
| `cloud_sync_enabled`, `cloud_sync_disabled` | `entry_point` | Cloud Sync preference |
| `cloud_sync_completed` | `trigger`, `sync_duration_ms` | A sync that moved data, or a manual one |
| `cloud_sync_failed` | `trigger`, `sync_duration_ms`, failure properties | Sync failed |
| `cloud_sync_conflict` | `operation`, `resource_type` | Sync conflict |
| `notification_shown` | `source_type`, `has_options`, `is_persistent` | Meeting notification |
| `notification_actioned` | `source_type`, `action`, `option_index` | Notification used |
| `notification_dismissed`, `notification_timed_out` | `source_type` | Notification closed |
| `collapsed_confirm`, `expanded_accept`, `option_selected`, `dismiss`, `collapsed_timeout`, `footer_action` | | 1.x notification names, sent alongside `notification_*` |
| `tab_opened` | `view` | Tab opened |
| `settings_changed` | `autostart`, `automatic_updates`, `auto_join_scheduled_meetings`, `auto_start_scheduled_meetings`, `auto_stop_meetings`, `floating_bar_enabled`, `show_app_in_dock`, `show_tray_icon`, `notification_detect`, `consent_auto_send_chat`, `capture_meeting_chat`, `capture_shared_screens` (each on or off) | A general setting saved |
| `paywall_viewed` | `entry_point`, `feature` | Paywall shown |
| `upgrade_clicked`, `trial_checkout_started` | `plan`, `period`, `source` | Checkout |
| `trial_flow_skipped` | `reason` | Trial offer skipped |
| `trial_flow_client_error` | failure properties | Trial flow failed in the app |
| `trial_offer_kept_personal_email`, `trial_offer_switch_to_work_email` | | Trial offer choice |
| `trial_payment_reminder_shown` | `days_remaining`, `reminder_threshold` | Trial reminder shown |
| `trial_payment_method_clicked` | `days_remaining`, `reminder_threshold`, `source` (`settings` from the account view) | Add payment method clicked |
| `referral_page_viewed`, `referral_link_copied` | `surface` | Referrals |
| `referral_nudge_shown`, `referral_nudge_clicked` | `surface`, `reminder_threshold` | Referrals |
| `update_failed` | failure properties | Update download or install failed |

## Version 1 to 2

Version 2 starts with the release that ships this schema. Compare across it with these changes in mind.

| Version 1 (2.0.0 to 2.0.10) | Version 2 |
| --- | --- |
| Signed-in events on the device id; devices aliased with `$merge_dangerously`, which left most split from their account | Signed-in events on the account's user id; no `$merge_dangerously` |
| No `is_internal` | `is_internal` on every event and person |
| Failure events without a cause (`recording_failed` had no properties) | `failure_stage`, `error_code`, `retryable`, `attempt` (and `sentry_event_id`) on every failure event |
| `trial_flow_client_error.stage` | `trial_flow_client_error.failure_stage` |
| `transcription_failed.error_code` always `unknown`, and no `provider`, for batch provider failures | Real `error_code` and `provider` |
| Setup failures reported under their pipeline stage | `failure_stage: setup` |
| `cloud_sync_failed` on every background retry (every 5 s) | Once per failure streak, plus every manual sync failure |
| `meeting_note_completed`, `welcome_meeting_note_completed`, `participant_assigned`, `contact_created` (speaker picker) missing | Sent again with the 1.x properties |
| No `update_failed` | `update_failed` |
| No `first_summary_viewed` | `first_summary_viewed` |
| `session_started` without `transcription_mode` | `transcription_mode` |
| `onboarding_login_skipped` without properties | `choice`: `skip` or `on_device` |
| Unlisted events and properties sent | Dropped by the client |
