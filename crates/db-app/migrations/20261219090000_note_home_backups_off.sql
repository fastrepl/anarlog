-- Attachments whose backup a move to this device turned off, per note, so
-- cancelling the move or moving the note back to Personal turns exactly those
-- back on and leaves attachments the user had already kept out of backup
-- alone. Local only; never CloudSync/E2EE-enabled.
CREATE TABLE IF NOT EXISTS note_home_backups_off (
  session_id TEXT NOT NULL,
  attachment_id TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  PRIMARY KEY (session_id, attachment_id)
) STRICT;
