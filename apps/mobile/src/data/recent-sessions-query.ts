import { ACCOUNT_SCOPE_CTE, visibleToAccount } from "./account-scope.ts";
import {
  mapTimelineRows,
  type TimelineRow,
  type TimelineSession,
} from "./timeline-model.ts";

export const MAX_RECENT_SESSIONS = 10;
export const MAX_RECENT_SESSIONS_DISPLAY = 5;
export const MAX_SUGGESTED_NOTES = 50;

export function recentSessionsKey(accountUserId: string | null): string {
  return `mobile_recent_sessions:${accountUserId ?? "local"}`;
}

const storedIds = (key: string) => `
  SELECT CAST(entry.key AS INTEGER) AS position, entry.value AS id
  FROM app_settings AS stored,
    json_each(CASE
      WHEN json_valid(stored.value_json) AND json_type(stored.value_json) = 'array'
      THEN stored.value_json ELSE '[]' END) AS entry
  WHERE stored.id = ${key} AND entry.type = 'text'
`;

export const REMEMBER_RECENT_SESSION_SQL = `
INSERT INTO app_settings (id, value_json, updated_at)
SELECT ?1, (
  SELECT json_group_array(id) FROM (
    SELECT id FROM (
      SELECT -1 AS position, ?2 AS id
      UNION ALL
      SELECT position, id FROM (${storedIds("?1")}) WHERE id <> ?2
    )
    ORDER BY position
    LIMIT ${MAX_RECENT_SESSIONS}
  )
), ?3
WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?2 AND deleted_at IS NULL)
ON CONFLICT(id) DO UPDATE SET
  value_json = excluded.value_json,
  updated_at = excluded.updated_at
`;

export const SEARCH_SUGGESTIONS_SQL = `
WITH ${ACCOUNT_SCOPE_CTE}, recent AS (${storedIds("?")}),
visible AS (
  SELECT id, title, created_at, event_json, folder_path
  FROM sessions
  WHERE deleted_at IS NULL AND ${visibleToAccount("sessions")}
),
shown_recent AS (
  SELECT visible.id, recent.position
  FROM recent
  JOIN visible ON visible.id = recent.id
  ORDER BY recent.position
  LIMIT ${MAX_RECENT_SESSIONS_DISPLAY}
)
SELECT
  sessions.id,
  sessions.title,
  sessions.created_at,
  sessions.event_json,
  sessions.folder_path,
  COALESCE((
    SELECT json_group_array(name)
    FROM (
      SELECT DISTINCT tags.name AS name
      FROM session_tags
      JOIN tags ON tags.id = session_tags.tag_id
      WHERE session_tags.session_id = sessions.id
        AND session_tags.deleted_at IS NULL
        AND tags.deleted_at IS NULL
        AND trim(tags.name) <> ''
      ORDER BY tags.name COLLATE NOCASE
    )
  ), '[]') AS tags_json,
  shown_recent.position IS NOT NULL AS recent
FROM visible AS sessions
LEFT JOIN shown_recent ON shown_recent.id = sessions.id
ORDER BY shown_recent.position IS NULL, shown_recent.position,
  sessions.created_at DESC, sessions.id DESC
LIMIT ${MAX_RECENT_SESSIONS_DISPLAY + MAX_SUGGESTED_NOTES + 1}
`;

export function mapSearchSuggestionRows(
  rows: (TimelineRow & { recent: number })[],
): { recent: TimelineSession[]; notes: TimelineSession[]; hasMore: boolean } {
  const recent = mapTimelineRows(rows.filter((row) => row.recent));
  const notes = mapTimelineRows(rows.filter((row) => !row.recent));
  return {
    recent,
    notes: notes.slice(0, MAX_SUGGESTED_NOTES),
    hasMore: notes.length > MAX_SUGGESTED_NOTES,
  };
}
