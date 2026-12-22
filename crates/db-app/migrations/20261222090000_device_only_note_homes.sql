-- While the device-only policy is in force, new notes are kept on this device
-- whatever home rules say, so none of them upload if the policy is lifted.
DROP VIEW IF EXISTS new_note_folder_homes;
DROP VIEW IF EXISTS new_note_homes;
CREATE VIEW IF NOT EXISTS new_note_homes AS
WITH
  personal(workspace_id) AS (
    SELECT NULLIF(json_extract(value_json, '$.workspace_id'), '')
    FROM app_settings WHERE id = 'cloudsync_workspace_binding'
      AND NOT EXISTS (SELECT 1 FROM managed_app_settings WHERE id = 'network_access')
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
      (SELECT workspace_id FROM personal),
      (SELECT NULLIF(json_extract(value_json, '$'), '')
       FROM app_settings WHERE id = 'device_home_workspace_id'
         AND EXISTS (SELECT 1 FROM managed_app_settings WHERE id = 'network_access'))
    )
  )
SELECT events.id AS event_id, COALESCE(
  (SELECT home_workspace_id FROM note_home_rules
   WHERE match_kind = 'calendar' AND match_value = calendars.id
     AND home_workspace_id IN (SELECT workspace_id FROM homes)),
  (SELECT home_workspace_id FROM note_home_rules
   WHERE match_kind = 'calendar_account'
     AND match_value = calendars.provider || ':' || CASE calendars.provider
       WHEN 'apple' THEN calendars.source
       ELSE calendars.connection_id
     END
     AND home_workspace_id IN (SELECT workspace_id FROM homes)),
  (SELECT workspace_id FROM fallback)
) AS workspace_id
FROM events LEFT JOIN calendars ON calendars.id = events.calendar_id
UNION ALL
SELECT '', (SELECT workspace_id FROM fallback);
CREATE VIEW IF NOT EXISTS new_note_folder_homes AS
WITH
  homes(workspace_id) AS (
    SELECT NULLIF(json_extract(value_json, '$.workspace_id'), '')
    FROM app_settings WHERE id = 'cloudsync_workspace_binding'
      AND NOT EXISTS (SELECT 1 FROM managed_app_settings WHERE id = 'network_access')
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
