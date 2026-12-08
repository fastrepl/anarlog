-- Local rules that pick the home of a new meeting note from the calendar it
-- came from. Never CloudSync/E2EE-enabled: calendar account identities stay on
-- this device.
CREATE TABLE IF NOT EXISTS note_home_rules (
  id TEXT PRIMARY KEY NOT NULL,
  match_kind TEXT NOT NULL CHECK (match_kind IN ('calendar_account', 'calendar')),
  match_value TEXT NOT NULL CHECK (length(match_value) BETWEEN 1 AND 512),
  home_workspace_id TEXT NOT NULL CHECK (length(home_workspace_id) > 0),
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  UNIQUE (match_kind, match_value)
) STRICT;

-- The home a new note gets, per event ('' for a note without one): the rule
-- for its calendar, then for its calendar account, then note_home_default,
-- then Personal, the library's sync workspace. A rule or default whose home no
-- longer exists is skipped. Calendar accounts are `provider:connection_id`, or
-- `apple:<EventKit source>`.
CREATE VIEW IF NOT EXISTS new_note_homes AS
WITH
  personal(workspace_id) AS (
    SELECT NULLIF(json_extract(value_json, '$.workspace_id'), '')
    FROM app_settings WHERE id = 'cloudsync_workspace_binding'
  ),
  homes(workspace_id) AS (
    SELECT workspace_id FROM personal
    UNION ALL
    SELECT NULLIF(json_extract(value_json, '$'), '')
    FROM app_settings WHERE id = 'device_home_workspace_id'
  ),
  fallback(workspace_id) AS (
    SELECT COALESCE(
      (SELECT json_extract(value_json, '$') FROM app_settings
       WHERE id = 'note_home_default'
         AND json_extract(value_json, '$') IN (SELECT workspace_id FROM homes)),
      (SELECT workspace_id FROM personal)
    )
  )
SELECT events.id AS event_id, COALESCE(
  (SELECT home_workspace_id FROM note_home_rules
   WHERE match_kind = 'calendar' AND match_value = calendars.id
     AND home_workspace_id IN (SELECT workspace_id FROM homes)),
  (SELECT home_workspace_id FROM note_home_rules
   WHERE match_kind = 'calendar_account'
     AND match_value = calendars.provider || ':' || CASE
       WHEN calendars.connection_id <> '' THEN calendars.connection_id
       ELSE calendars.source
     END
     AND home_workspace_id IN (SELECT workspace_id FROM homes)),
  (SELECT workspace_id FROM fallback)
) AS workspace_id
FROM events LEFT JOIN calendars ON calendars.id = events.calendar_id
UNION ALL
SELECT '', (SELECT workspace_id FROM fallback);
