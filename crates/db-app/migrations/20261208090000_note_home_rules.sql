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
