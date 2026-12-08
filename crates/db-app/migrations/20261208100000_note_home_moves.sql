-- One row per note moved between homes. The work a move leaves for later
-- (attachments, server history) resumes from here after a crash, and edits
-- another device makes in the old home after the move are kept as conflicts
-- instead of recreating the note there. Never CloudSync/E2EE-enabled.
CREATE TABLE IF NOT EXISTS note_home_moves (
  id TEXT PRIMARY KEY NOT NULL,
  session_id TEXT NOT NULL,
  from_workspace_id TEXT NOT NULL,
  to_workspace_id TEXT NOT NULL,
  phase TEXT NOT NULL DEFAULT 'moved' CHECK (phase IN ('moved', 'attachments', 'purge', 'done')),
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;

CREATE INDEX IF NOT EXISTS idx_note_home_moves_session
  ON note_home_moves(session_id, from_workspace_id, created_at);
