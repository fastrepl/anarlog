-- Contacts read from Google stay on this device and must never sync, be shared, or reach AI.
CREATE TABLE IF NOT EXISTS local_google_contact_sources (
  account_id TEXT PRIMARY KEY NOT NULL,
  connection_id TEXT NOT NULL DEFAULT '',
  import_id TEXT NOT NULL DEFAULT '',
  synced_at TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS local_google_contacts (
  id TEXT PRIMARY KEY NOT NULL,
  account_id TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL DEFAULT '',
  emails_json TEXT NOT NULL DEFAULT '[]',
  organization TEXT NOT NULL DEFAULT '',
  job_title TEXT NOT NULL DEFAULT '',
  photo_url TEXT NOT NULL DEFAULT ''
) STRICT;
CREATE INDEX IF NOT EXISTS idx_local_google_contacts_account
  ON local_google_contacts(account_id);
