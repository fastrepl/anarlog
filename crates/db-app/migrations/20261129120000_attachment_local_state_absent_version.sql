-- Record which recording version was locally evicted so retention absence markers
-- do not suppress automatic hydration of newer recordings under the same attachment id,
-- and track unfinished local unlinks separately from confirmed absence.
ALTER TABLE attachment_local_state ADD COLUMN absent_sha256 TEXT NOT NULL DEFAULT '';
ALTER TABLE attachment_local_state ADD COLUMN pending_unlink INTEGER NOT NULL DEFAULT 0 CHECK (pending_unlink IN (0, 1));

-- Backfill recoverable legacy eviction markers for primary session audio rows that were
-- already marked absent before absent_sha256 existed, while leaving ordinary missing-file
-- preservation/restore states (which carry a pending download job) untouched.
UPDATE attachment_local_state
SET absent_sha256 = COALESCE(
  (
    SELECT attachment.sha256
    FROM session_attachments AS attachment
    WHERE attachment.id = attachment_local_state.attachment_id
      AND attachment.source_type = 'session_audio'
      AND attachment.source_id = 'primary'
      AND length(attachment.sha256) = 64
      AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
  ),
  ''
)
WHERE availability = 'absent'
  AND absent_sha256 = ''
  AND EXISTS (
    SELECT 1
    FROM session_attachments AS attachment
    WHERE attachment.id = attachment_local_state.attachment_id
      AND attachment.source_type = 'session_audio'
      AND attachment.source_id = 'primary'
      AND length(attachment.sha256) = 64
      AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
  )
  AND NOT EXISTS (
    SELECT 1
    FROM attachment_transfer_jobs AS job
    WHERE job.attachment_id = attachment_local_state.attachment_id
      AND job.direction = 'download'
      AND job.phase <> 'completed'
  );
