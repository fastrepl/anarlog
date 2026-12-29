# Desktop analytics events

`schema.rs` is the source of truth: the analytics client drops any event or property it doesn't list, and `tracked_events_use_only_allowlisted_properties` fails CI when a call site sends an unlisted one. Update this file in the same change.

Events go to PostHog only while "Share usage data" is on. Nothing here carries transcript, note or audio content, meeting titles, participant names, emails, file paths or raw error text.

Each event is sent when it happens and is never stored on disk. The one wait is at launch: when the install id is linked to an account, events from before the saved sign-in is restored are held in memory (up to 32) and sent once it's known whose they are. Delivery is best-effort: an event is dropped when its request fails, 32 requests are already in flight, or the app closes while it's held. At quit, the app doesn't wait for telemetry, so `app_exit_requested` and events sent while the quit finishes (such as `recording_completed` and `session_completed` after Stop and Quit) may not arrive. Don't count them as exact.

## Identity

- Signed in: events and `$set` use the account's user id (Supabase `auth.users.id`) as `distinct_id` as soon as the local sign-in is known. `$identify` sets the person properties below, and links the install id as `$anon_distinct_id` only when that id isn't linked to another account. A failed `$identify` is sent again with a later event, at most once a minute.
- Signed out: events use a random install id kept in app data, never derived from the machine. Signing out, including from the CLI while the app is closed, replaces it, so later signed-out events don't join the previous account. Signing in again links only the id used since that sign-out, to whichever account signs in.
- Updates and reinstalls that keep the app data keep the install id. Deleting the app data creates a new one, so a person is recognized afterwards only by signing in.
- 1.x and 2.0.0 to 2.0.10 used a device fingerprint, which the app no longer reads for analytics. People who were signed out across that update start over as a new person; signed-in people continue on their user id.
- `account` group: keyed by the user id, with `plan`, `created_at` and `trial_end_date`.

## Properties on every event

| Property | Meaning |
| --- | --- |
| `analytics_schema_version` | `2` from this schema on; `1` before |
| `is_internal` | Team account (fastrepl.com, hyprnote.com, anarlog.so), Dev or Staging build, or CI run |
| `surface`, `app_shell` | `desktop`, `gpui` |
| `app_version`, `git_hash`, `app_identifier`, `bundle_id` | Build |
| `os`, `arch` | Platform |
| `os_version` | OS version, as in `$set` (`15.4.1`, `ubuntu-24.04`) |
| `build_channel` | `stable`, `nightly`, `staging`, `dev` |
| `cpu_class` | `apple_m1`, `apple_m2`, ... by Apple silicon generation (Pro, Max and Ultra count as their generation), `apple_other`, `intel`, `amd`, `arm_other`, `other`; never the CPU's name |
| `ram_gb_bucket` | Installed memory rounded to the nearest common size: `8_or_less`, `16` (16 and 18 GB), `24`, `32` (32 and 36 GB), `48_64`, `96_plus`, `unknown` |
| `locale` | System locale as language and region (`en-US`, `ko-KR`; `pt` when it has no region), `unknown` when unset |
| `plan` | Account plan (`free`, `lite`, `trial`, `pro`, `enterprise`) or `signed_out`; absent until the account has loaded, and after a trial ends until the account refreshes |
| `$session_id` | PostHog session; rotates after 30 minutes idle or 24 hours |

## Person properties

`is_signed_up`, `is_internal`, `plan` (`free`, `lite`, `trial`, `pro`, `enterprise`), `account_created_date`, `trial_end_date`, `has_configured_ai`, `app_version`, `app_shell`, `platform`, `os_version`, `spoken_languages`, `current_stt_provider`, `current_stt_model`, `current_llm_provider`, `current_llm_model`. The analytics client builds `$set` itself; an event can't carry its own.

## Timings

Whole milliseconds, measured on the device with a monotonic clock.

| Property | Event | Measures |
| --- | --- | --- |
| `app_start_ms` | `app_started` | Process start (top of `main`) to the database being ready, consent loaded and the saved sign-in restored |
| `start_latency_ms` | `session_started` | The start request reaching the capture worker to capture being live |
| `transcription_latency_ms` | `transcription_completed`, `transcription_failed` | Recordings: capture stopping to the transcript being saved (or failing). Uploaded or re-transcribed audio: the provider request to the transcript being saved (or failing) |
| `first_transcript_latency_ms` | `transcription_completed` with `mode: live` | Capture going live to the first finalized words; `null` when none arrived |
| `summary_latency_ms` | `note_enhanced`, `enhancement_failed` | Summary generation starting to the summary being saved (or failing) |

## Coverage properties

`transcription_completed` and `transcription_failed` carry these when the on-device Soniqo engine transcribed the audio in windows: a recorded meeting, uploaded or re-transcribed audio, or the gaps a live session repaired. They are window counts and one ratio; no text, timestamps or audio. Events without on-device windows leave them out. A window that returned no words over less than 3 s of detected speech is silent and doesn't count toward the ratio.

| Property | Meaning |
| --- | --- |
| `coverage_ratio` | Share of windows with speech whose speech the transcript kept; `null` when no window had speech |
| `empty_on_speech_windows` | Windows with 3 s or more of detected speech that returned no words |
| `truncated_windows` | Windows whose text stops more than 3 s before their speech does, or holds under one letter or digit per second over 5 s of speech |
| `failed_windows` | Windows the engine failed to transcribe |

## Failure properties

Every failure event (`session_start_failed`, `recording_failed`, `transcription_failed`, `enhancement_failed`, `title_generation_failed`, `chat_response_failed`, `cloud_sync_failed`, `auth_failed`, `trial_flow_client_error`, `search_performed` with `outcome: failed`, `update_failed`) carries:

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
| `app_first_opened` | `first_open_marker` | First launch of a new install, once. Not sent when an earlier version already ran with this app data, when usage data was off at the first launch (even if it's turned on later), or when `store.json` can't be read. A failed send is retried at the next launch |
| `app_started` | `app_start_ms` | App launched |
| `app_opened`, `show_main_window`, `app_exit_requested` | | App lifecycle |
| `onboarding_step_viewed`, `onboarding_step_completed`, `onboarding_step_skipped` | `step`, `platform` | Onboarding |
| `onboarding_completed` | | Onboarding |
| `onboarding_login_skipped` | `choice`: `skip`, or `on_device` when on-device AI (Apple Speech and Apple Intelligence) was picked instead of an account | Account step left signed out |
| `auth_started` | `entry_point`, `method` | Sign-in begins |
| `auth_failed` | `entry_point`, `method`, failure properties | Sign-in fails |
| `user_signed_in` | `download_utm_source`, `download_utm_medium`, `download_utm_campaign`, `download_landing_path`, `download_referrer_domain`: first-touch labels of a consented website download, once, from the sign-in hand-off | Sign-in completes |
| `user_signed_out` | | Sign-out |
| `permission_requested` | `permission`, `entry_point`, `action`, `previous_status` | macOS permission prompt |
| `permission_resolved` | `permission`, `entry_point`, `status` | Permission answered |
| `ai_provider_configured` | `provider`, `type` | Provider connected |
| `note_created` | `has_event_id` | New note |
| `note_edited` | `has_content` | An edited memo with text was saved: once per note and window until the app restarts, never for the onboarding demo note. Edits to summaries, titles and transcripts don't count. 1.x sent it each time a note was reopened and edited, before the save, and counted the demo note |
| `session_started` | `stt_provider`, `stt_model`, `has_calendar_event`, `transcription_mode` (`live`, `batch`, `batch_only_setup_required`), `setup_reason` (record-only starts), `start_latency_ms` | Recording begins |
| `session_start_failed` | failure properties | Recording couldn't start |
| `recording_started` | `provider` | Capture is live |
| `recording_completed` | | Capture stopped normally |
| `recording_failed` | failure properties | Capture failed |
| `session_completed` | `completion_reason`, `duration_seconds`, `transcription_requested` | Session closed |
| `transcription_completed` | `mode`, `provider`, `transcription_latency_ms`, `first_transcript_latency_ms` (live), coverage properties (on-device) | Transcript saved |
| `transcription_failed` | `mode`, `provider`, `transcription_latency_ms`, failure properties, coverage properties (on-device) | Transcription failed |
| `note_enhanced` | `is_auto`, `llm_provider`, `llm_model`, `used_template`, `summary_latency_ms` | Summary generated |
| `enhancement_failed` | `is_auto`, `llm_provider`, `summary_latency_ms`, failure properties | Summary failed |
| `title_generation_failed` | `is_auto`, `llm_provider`, failure properties | An untitled note's title couldn't be generated or saved after its summary; the note stays untitled |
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
| `settings_changed` | `autostart`, `automatic_updates`, `auto_join_scheduled_meetings`, `auto_start_scheduled_meetings`, `auto_pre_meeting_brief`, `auto_stop_meetings`, `floating_bar_enabled`, `show_app_in_dock`, `show_tray_icon`, `notification_detect`, `consent_auto_send_chat`, `capture_meeting_chat`, `capture_shared_screens` (each on or off) | A general setting saved |
| `paywall_viewed` | `entry_point`, `feature` | Paywall shown |
| `upgrade_clicked`, `trial_checkout_started` | `target_plan` (the plan being bought), `period`, `source` | Checkout |
| `trial_flow_skipped` | `reason` | Trial offer skipped |
| `trial_flow_client_error` | failure properties | Trial flow failed in the app |
| `trial_offer_kept_personal_email`, `trial_offer_switch_to_work_email` | | Trial offer choice |
| `trial_payment_reminder_shown` | `days_remaining`, `reminder_threshold` | Trial reminder shown |
| `trial_payment_method_clicked` | `days_remaining`, `reminder_threshold`, `source` (`settings` from the account view) | Add payment method clicked |
| `referral_page_viewed`, `referral_link_copied` | `surface` | Referrals |
| `github_star_prompt_shown`, `github_star_prompt_clicked`, `github_star_prompt_dismissed` | | Home's GitHub star card: shown (once per launch), Star on GitHub pressed (sent at the press, before GitHub opens), or dismissed. Only the first answer is sent |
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
| `os_version` and `plan` only as person properties; no build channel, device class or locale | `build_channel`, `os_version`, `plan`, `cpu_class`, `ram_gb_bucket`, `locale` on every event |
| No timings | `app_start_ms`, `start_latency_ms`, `transcription_latency_ms`, `first_transcript_latency_ms`, `summary_latency_ms` |
| `upgrade_clicked.plan`, `trial_checkout_started.plan`: the plan being bought | `target_plan`; `plan` is the account's current plan on every event |
| `onboarding_login_skipped` without properties | `choice`: `skip` or `on_device` |
| Unlisted events and properties sent | Dropped by the client |
