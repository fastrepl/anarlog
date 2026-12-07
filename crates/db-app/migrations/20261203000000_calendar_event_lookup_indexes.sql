-- Support indexed external-event lookups for calendar loading and note linking
-- without scanning full session or event history.
CREATE INDEX IF NOT EXISTS idx_sessions_external_event
ON sessions(external_provider, external_event_id, created_at, id)
WHERE deleted_at IS NULL AND external_event_id <> '';

CREATE INDEX IF NOT EXISTS idx_events_provider_tracking_id
ON events(provider, tracking_id_event)
WHERE deleted_at IS NULL AND tracking_id_event <> '';
