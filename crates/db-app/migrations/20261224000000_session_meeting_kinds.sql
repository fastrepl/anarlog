-- Kind of meeting a note's summary was about, for its icon in Home. Local only;
-- never CloudSync/E2EE-enabled. Readers treat a kind they do not know as none.
CREATE TABLE IF NOT EXISTS session_meeting_kinds (
  session_id TEXT PRIMARY KEY NOT NULL,
  kind TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
