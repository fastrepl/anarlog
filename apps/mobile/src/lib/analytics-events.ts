export const ANALYTICS_EVENTS = {
  $app_backgrounded: [],
  $app_opened: [],
  $identify: [],
  $screen: ["$screen_name"],
  app_first_opened: ["first_open_marker"],
  app_started: [],
  audio_restored: ["entry_point", "content_type", "size_bytes"],
  auth_failed: ["method", "sign_in_method", "failure_stage"],
  auth_started: ["method", "sign_in_method", "entry_point"],
  billing_refresh_pending: ["entry_point", "checkout_type"],
  checkout_canceled: ["checkout_type", "entry_source"],
  checkout_failed: ["checkout_type", "entry_source"],
  checkout_returned: ["checkout_type", "entry_source"],
  file_downloaded: ["entry_point", "file_type", "size_bytes"],
  file_shared: ["entry_point", "file_type"],
  file_uploaded: ["entry_point", "file_type", "content_type", "size_bytes"],
  mobile_access_unlocked: ["entry_point", "checkout_type"],
  note_created: ["entry_point", "has_initial_title"],
  note_edited: ["edit_type", "body_format"],
  note_opened: ["entry_point"],
  paywall_viewed: ["entry_point", "feature"],
  permission_requested: ["permission", "entry_point", "action"],
  permission_resolved: ["permission", "entry_point", "status"],
  recording_completed: [
    "duration_seconds",
    "completion_reason",
    "transcription_requested",
    "transcription_mode",
  ],
  recording_failed: ["failure_stage"],
  recording_recovered: ["recording_count"],
  recording_started: ["entry_point", "transcription_mode"],
  search_performed: ["entry_point", "result_count", "entity_types"],
  search_result_opened: ["entry_point", "result_type"],
  session_completed: [
    "duration_seconds",
    "completion_reason",
    "transcription_requested",
    "transcription_mode",
  ],
  session_start_failed: ["failure_stage"],
  session_started: ["entry_point", "transcription_mode"],
  transcription_completed: ["mode", "entry_point"],
  transcription_failed: ["mode", "entry_point", "failure_stage"],
  upgrade_clicked: ["target_plan", "period", "source"],
  user_signed_in: ["method"],
  user_signed_out: [],
} as const satisfies Record<string, readonly string[]>;

export type AnalyticsEvent = keyof typeof ANALYTICS_EVENTS;

export type AnalyticsProperty<E extends AnalyticsEvent> =
  (typeof ANALYTICS_EVENTS)[E][number];

export function allowlistedProperties(
  event: string,
  properties: Record<string, unknown>,
): Record<string, unknown> | null {
  if (!Object.hasOwn(ANALYTICS_EVENTS, event)) return null;
  const allowed: readonly string[] = ANALYTICS_EVENTS[event as AnalyticsEvent];
  return Object.fromEntries(
    Object.entries(properties).filter(([key]) => allowed.includes(key)),
  );
}
