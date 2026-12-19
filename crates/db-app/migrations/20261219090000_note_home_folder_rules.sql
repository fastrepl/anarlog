-- Local rules that pick the home of a new note created inside a folder. A rule
-- belongs to the folder row, so it follows the folder through renames and
-- moves, and stops applying once the folder is deleted. Never
-- CloudSync/E2EE-enabled: like note_home_rules, they stay on this device.
CREATE TABLE IF NOT EXISTS note_home_folder_rules (
  folder_id TEXT PRIMARY KEY NOT NULL CHECK (length(folder_id) > 0),
  home_workspace_id TEXT NOT NULL CHECK (length(home_workspace_id) > 0),
  created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;

-- The home a new note created inside each live folder gets: the rule of the
-- nearest live folder at or above it, or NULL when none applies and the note
-- falls back to new_note_homes. A rule whose home no longer exists is skipped.
CREATE VIEW IF NOT EXISTS new_note_folder_homes AS
WITH
  homes(workspace_id) AS (
    SELECT NULLIF(json_extract(value_json, '$.workspace_id'), '')
    FROM app_settings WHERE id = 'cloudsync_workspace_binding'
    UNION ALL
    SELECT NULLIF(json_extract(value_json, '$'), '')
    FROM app_settings WHERE id = 'device_home_workspace_id'
  )
SELECT folder.path AS folder_path, (
  SELECT rule.home_workspace_id
  FROM note_home_folder_rules AS rule
  JOIN folders AS ruled ON ruled.id = rule.folder_id AND ruled.deleted_at IS NULL
  WHERE (folder.path = ruled.path
      OR substr(folder.path, 1, length(ruled.path) + 1) = ruled.path || '/')
    AND rule.home_workspace_id IN (SELECT workspace_id FROM homes)
  ORDER BY length(ruled.path) DESC
  LIMIT 1
) AS workspace_id
FROM folders AS folder
WHERE folder.deleted_at IS NULL AND folder.path <> '';
