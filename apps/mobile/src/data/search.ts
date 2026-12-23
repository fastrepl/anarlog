import { ACCOUNT_SCOPE_CTE, visibleToAccount } from "@/data/account-scope";
import {
  mapTimelineRows,
  type TimelineRow,
  type TimelineSession,
} from "@/data/timeline-model";
import { useLiveQuery } from "@/db";

const SEARCH_SQL = `
WITH ${ACCOUNT_SCOPE_CTE}
SELECT DISTINCT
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
  ), '[]') AS tags_json
FROM sessions
LEFT JOIN session_documents AS note
  ON note.session_id = sessions.id AND note.kind = 'note' AND note.deleted_at IS NULL
WHERE sessions.deleted_at IS NULL
  AND ${visibleToAccount("sessions")}
  AND (
    sessions.title LIKE ? ESCAPE '\\'
    OR CASE
      WHEN note.body_format <> 'prosemirror_json' THEN note.body LIKE ?3 ESCAPE '\\'
      WHEN json_valid(note.body) THEN EXISTS (
        SELECT 1 FROM json_tree(note.body, '$.content') AS part
        WHERE part.fullkey NOT GLOB '*.attrs*'
          AND part.fullkey NOT GLOB '*.marks*'
          AND CASE
            WHEN part.key = 'text' AND part.type = 'text' THEN part.atom
            WHEN part.type = 'object' THEN CASE
              WHEN json_extract(part.value, '$.type') = 'mention-@'
                AND json_type(part.value, '$.attrs.label') = 'text'
                THEN json_extract(part.value, '$.attrs.label')
              WHEN json_extract(part.value, '$.type') = 'fileAttachment'
                AND json_type(part.value, '$.attrs.name') = 'text'
                THEN json_extract(part.value, '$.attrs.name')
            END
          END LIKE ?3 ESCAPE '\\'
      )
    END
  )
ORDER BY sessions.created_at DESC
LIMIT 51
`;

function escapeLike(term: string): string {
  return term.replace(/[\\%_]/g, (char) => `\\${char}`);
}

export function useSessionSearch(
  query: string,
  accountUserId: string | null,
): {
  results: TimelineSession[];
  isLoading: boolean;
  error: Error | null;
  hasMore: boolean;
} {
  const term = query.trim();
  const pattern = `%${escapeLike(term)}%`;
  const { data, isLoading, error } = useLiveQuery<
    TimelineRow,
    TimelineSession[]
  >({
    sql: SEARCH_SQL,
    params: [accountUserId, pattern, pattern],
    enabled: term !== "",
    mapRows: mapTimelineRows,
  });
  return {
    results: term === "" ? [] : (data?.slice(0, 50) ?? []),
    isLoading,
    error,
    hasMore: term !== "" && (data?.length ?? 0) > 50,
  };
}
