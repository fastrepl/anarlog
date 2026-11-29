-- Record which recording version was locally evicted so retention absence markers
-- do not suppress automatic hydration of newer recordings under the same attachment id.
ALTER TABLE attachment_local_state ADD COLUMN absent_sha256 TEXT NOT NULL DEFAULT '';
