import { ACCOUNT_SCOPE_CTE, visibleToAccount } from "@/data/account-scope";
import {
  markdownWithTitle,
  plainTextToDoc,
  retitleBody,
} from "@/data/note-doc";
import {
  mapSessionDetailRows,
  type SessionDetail,
  type NoteDocument,
  type SessionDetailRow,
} from "@/data/session-detail";
import { execute, executeTransaction, useLiveQuery } from "@/db";
import { captureAnalytics } from "@/lib/analytics";
import { DEFAULT_USER_ID, id, nowIso } from "@/lib/ids";

const SESSION_INSERT_SQL = `
INSERT INTO sessions (
  id, workspace_id, owner_user_id, title, event_json, created_at,
  updated_at, deleted_at
) VALUES (
  ?, (SELECT workspace_id FROM new_note_homes WHERE event_id = ''), COALESCE(
    (SELECT library_workspace_id FROM local_library_connections WHERE active = 1),
    NULLIF(NULLIF(?, ''), '00000000-0000-0000-0000-000000000000'),
    NULLIF((
      SELECT json_extract(value_json, '$.workspace_id')
      FROM app_settings WHERE id = 'cloudsync_workspace_binding'
    ), '')
  ), ?, ?, ?, ?, NULL
)
`;

const NOTE_INSERT_SQL = `
INSERT INTO session_documents (
  id, workspace_id, session_id, kind, body_format, body, created_by,
  updated_by, created_at, updated_at, deleted_at
)
SELECT ?, workspace_id, id, 'note', 'prosemirror_json', ?,
  owner_user_id, owner_user_id, ?, ?, NULL
FROM sessions
WHERE id = ? AND deleted_at IS NULL
`;

const SELF_HUMAN_UPSERT_SQL = `
INSERT INTO humans (id, workspace_id, owner_user_id, updated_at, deleted_at)
SELECT session.owner_user_id, NULLIF((
    SELECT json_extract(value_json, '$.workspace_id')
    FROM app_settings WHERE id = 'cloudsync_workspace_binding'
  ), ''), session.owner_user_id, ?, NULL
FROM sessions AS session WHERE session.id = ? AND session.deleted_at IS NULL
ON CONFLICT(id) DO UPDATE SET deleted_at = NULL, updated_at = excluded.updated_at
`;

const OWNER_PARTICIPANT_INSERT_SQL = `
INSERT INTO session_participants (
  id, workspace_id, owner_user_id, session_id, human_id, source,
  created_at, updated_at, deleted_at
)
SELECT ?, session.workspace_id, session.owner_user_id, session.id,
  session.owner_user_id, 'manual', ?, ?, NULL
FROM sessions AS session WHERE session.id = ? AND session.deleted_at IS NULL
`;

export async function createSession(options?: {
  sessionId?: string;
  ownerUserId?: string;
  title?: string;
  createdAt?: string;
  entryPoint?:
    | "new_note"
    | "start_listening"
    | "voice_memo_import"
    | "watch_recording";
  trackCreated?: boolean;
}): Promise<string> {
  const sessionId = options?.sessionId ?? id();
  if (options?.sessionId) {
    const existing = (
      await execute<{
        owner_user_id: string;
        deleted_at: string | null;
        requested_owner_id: string;
      }>(
        `SELECT owner_user_id, deleted_at,
          COALESCE((SELECT library_workspace_id FROM local_library_connections WHERE account_user_id = ?2), ?2) AS requested_owner_id
         FROM sessions WHERE id = ?1 LIMIT 1`,
        [sessionId, options.ownerUserId ?? ""],
      )
    )[0];
    if (existing) {
      if (
        options.ownerUserId &&
        existing.owner_user_id !== existing.requested_owner_id
      ) {
        throw new Error("Session owner does not match the requested owner");
      }
      if (existing.deleted_at) {
        const restoredAt = nowIso();
        await executeTransaction([
          {
            sql: "UPDATE sessions SET deleted_at = NULL, updated_at = ? WHERE id = ?",
            params: [restoredAt, sessionId],
          },
          {
            sql: "UPDATE session_documents SET deleted_at = NULL, updated_at = ? WHERE session_id = ?",
            params: [restoredAt, sessionId],
          },
          {
            sql: "UPDATE session_participants SET deleted_at = NULL, updated_at = ? WHERE session_id = ?",
            params: [restoredAt, sessionId],
          },
        ]);
      }
      return sessionId;
    }
  }

  const participantId = id();
  const now = nowIso();
  const createdAt = options?.createdAt ?? now;
  const title = options?.title ?? "";

  await executeTransaction([
    {
      sql: SESSION_INSERT_SQL,
      params: [
        sessionId,
        options?.ownerUserId ?? DEFAULT_USER_ID,
        title,
        "",
        createdAt,
        createdAt,
      ],
    },
    { sql: NOTE_INSERT_SQL, params: [sessionId, "", now, now, sessionId] },
    { sql: SELF_HUMAN_UPSERT_SQL, params: [now, sessionId] },
    {
      sql: OWNER_PARTICIPANT_INSERT_SQL,
      params: [participantId, now, now, sessionId],
    },
  ]);

  if (options?.trackCreated !== false) {
    captureAnalytics("note_created", {
      entry_point: options?.entryPoint ?? "new_note",
      has_initial_title: Boolean(options?.title),
    });
  }
  return sessionId;
}

export type { SessionDetail } from "@/data/session-detail";

const SESSION_DETAIL_SQL = `
WITH ${ACCOUNT_SCOPE_CTE}
SELECT
  sessions.id,
  sessions.title,
  sessions.created_at,
  note.id AS note_id,
  note.body AS raw_body,
  COALESCE(note.body_format, 'prosemirror_json') AS raw_body_format,
  COALESCE((
    SELECT json_group_array(json_object(
      'id', document.id, 'title', document.title,
      'body', document.body, 'body_format', document.body_format,
      'kind', document.kind, 'template_id', document.template_id,
      'sort_order', document.sort_order
    )) FROM session_documents AS document
    WHERE document.session_id = sessions.id
      AND document.kind IN ('summary', 'template_output') AND document.deleted_at IS NULL
  ), '[]') AS summary_documents_json
FROM sessions
LEFT JOIN session_documents AS note
  ON note.id = COALESCE(
    (
      SELECT canonical.id
      FROM session_documents AS canonical
      WHERE canonical.id = sessions.id
        AND canonical.session_id = sessions.id
        AND canonical.kind = 'note'
        AND canonical.deleted_at IS NULL
      LIMIT 1
    ),
    (
      SELECT fallback.id
      FROM session_documents AS fallback
      WHERE fallback.session_id = sessions.id
        AND fallback.kind = 'note'
        AND fallback.deleted_at IS NULL
      ORDER BY fallback.created_at, fallback.id
      LIMIT 1
    )
  )
WHERE sessions.id = ? AND sessions.deleted_at IS NULL
  AND ${visibleToAccount("sessions")}
`;

export function useSessionDetail(
  sessionId: string,
  accountUserId: string | null = null,
): {
  data: SessionDetail | null;
  isLoading: boolean;
} {
  const { data, isLoading } = useLiveQuery<
    SessionDetailRow,
    SessionDetail | null
  >({
    sql: SESSION_DETAIL_SQL,
    params: [accountUserId, sessionId],
    mapRows: mapSessionDetailRows,
  });
  return { data: data ?? null, isLoading };
}

const NOTE_UPSERT_SQL = `
INSERT INTO session_documents (
  id, workspace_id, session_id, kind, body_format, body, created_by,
  updated_by, created_at, updated_at, deleted_at
)
SELECT ?, workspace_id, id, 'note', ?, ?,
  owner_user_id, owner_user_id, ?, ?, NULL
FROM sessions
WHERE id = ? AND deleted_at IS NULL
ON CONFLICT(id) DO UPDATE SET
  body_format = excluded.body_format,
  body = excluded.body,
  updated_by = excluded.updated_by,
  updated_at = excluded.updated_at,
  deleted_at = NULL
`;

const SESSION_TITLE_UPDATE_SQL =
  "UPDATE sessions SET title = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL";
const NOTE_EDIT_ANALYTICS_SESSION_MS = 30 * 60 * 1_000;
const MAX_TRACKED_NOTE_EDIT_SESSIONS = 512;
const lastTrackedNoteEditAt = new Map<string, number>();

function captureNoteEditOnce(
  sessionId: string,
  editType: "body" | "title",
  bodyFormat?: "prosemirror_json" | "markdown",
) {
  const key = `${sessionId}:${editType}`;
  const now = Date.now();
  const lastTrackedAt = lastTrackedNoteEditAt.get(key);
  if (
    lastTrackedAt !== undefined &&
    now - lastTrackedAt < NOTE_EDIT_ANALYTICS_SESSION_MS
  ) {
    lastTrackedNoteEditAt.delete(key);
    lastTrackedNoteEditAt.set(key, lastTrackedAt);
    return;
  }

  lastTrackedNoteEditAt.delete(key);
  lastTrackedNoteEditAt.set(key, now);
  while (lastTrackedNoteEditAt.size > MAX_TRACKED_NOTE_EDIT_SESSIONS) {
    const oldestKey = lastTrackedNoteEditAt.keys().next().value;
    if (oldestKey === undefined) {
      break;
    }
    lastTrackedNoteEditAt.delete(oldestKey);
  }
  captureAnalytics("note_edited", {
    edit_type: editType,
    ...(bodyFormat ? { body_format: bodyFormat } : {}),
  });
}

export async function saveSessionNote(
  sessionId: string,
  input: {
    title: string;
    bodyText: string;
    bodyFormat: "prosemirror_json" | "markdown";
    base?: NoteDocument;
    baseTitle?: string;
  },
): Promise<string | null> {
  const now = nowIso();
  const body =
    input.bodyFormat === "markdown"
      ? markdownWithTitle(input.title, input.bodyText)
      : plainTextToDoc(input.title, input.bodyText);

  if (input.base) {
    const base = input.base;
    const matches = `SELECT 1 FROM session_documents AS document
      JOIN sessions AS session ON session.id = document.session_id
      WHERE document.id = ? AND document.session_id = ? AND document.kind = 'note'
        AND document.body = ? AND document.body_format = ? AND session.title = ?
        AND document.deleted_at IS NULL AND session.deleted_at IS NULL`;
    const matchParams = [
      base.id,
      sessionId,
      base.body,
      base.bodyFormat,
      input.baseTitle ?? input.title,
    ];
    const results = await executeTransaction([
      {
        // Keep the losing draft recoverable without replacing newly synced content.
        sql: `INSERT INTO e2ee_field_conflicts
          (id, workspace_id, table_name, row_id, field_name, lost_side, value_json, created_at)
          SELECT ?, workspace_id, 'session_documents', ?, 'body', 'local', ?, ? FROM sessions
          WHERE id = ? AND NOT EXISTS (${matches})`,
        params: [
          id(),
          base.id,
          JSON.stringify(body),
          now,
          sessionId,
          ...matchParams,
        ],
      },
      {
        sql: `UPDATE session_documents SET body = ?, body_format = ?, updated_at = ?
          WHERE id = ? AND EXISTS (${matches})`,
        params: [body, input.bodyFormat, now, base.id, ...matchParams],
      },
      {
        sql: `${SESSION_TITLE_UPDATE_SQL} AND changes() = 1 AND title = ?`,
        params: [input.title, now, sessionId, input.baseTitle ?? input.title],
      },
    ]);
    if (results[1] !== 1) {
      if (results[0] !== 1)
        throw new Error(
          "The note is no longer available. Your edits could not be saved.",
        );
      return null;
    }
    captureNoteEditOnce(sessionId, "body", input.bodyFormat);
    return body;
  }

  const results = await executeTransaction([
    {
      sql: SESSION_TITLE_UPDATE_SQL,
      params: [input.title, now, sessionId],
    },
    {
      sql: NOTE_UPSERT_SQL,
      params: [sessionId, input.bodyFormat, body, now, now, sessionId],
    },
  ]);
  if (results[1] !== 1) {
    throw new Error(
      "The note is no longer available. Your edits could not be saved.",
    );
  }
  captureNoteEditOnce(sessionId, "body", input.bodyFormat);
  return body;
}

// Mirrors desktop buildSessionTombstoneStatements: one transaction, the same
// tombstone timestamp on the session and all child rows.
const TOMBSTONE_CHILD_TABLES = [
  "session_documents",
  "transcripts",
  "session_participants",
  "session_tags",
  "action_items",
  "session_attachments",
];

export async function deleteSession(sessionId: string): Promise<void> {
  const now = nowIso();
  await executeTransaction([
    ...TOMBSTONE_CHILD_TABLES.map((table) => ({
      sql: `UPDATE ${table} SET deleted_at = ?, updated_at = ? WHERE session_id = ? AND deleted_at IS NULL`,
      params: [now, now, sessionId],
    })),
    {
      sql: "UPDATE entity_mentions SET deleted_at = ?, updated_at = ? WHERE deleted_at IS NULL AND ((source_type = 'session' AND source_id = ?) OR (target_type = 'session' AND target_id = ?))",
      params: [now, now, sessionId, sessionId],
    },
    {
      sql: "UPDATE sessions SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
      params: [now, now, sessionId],
    },
  ]);
}

export async function saveSessionTitle(
  sessionId: string,
  title: string,
): Promise<void> {
  const now = nowIso();
  const rows = await execute<{ body: string; body_format: string }>(
    "SELECT body, body_format FROM session_documents WHERE id = ? AND kind = 'note' AND deleted_at IS NULL LIMIT 1",
    [sessionId],
  );
  const statements = [
    { sql: SESSION_TITLE_UPDATE_SQL, params: [title, now, sessionId] },
  ];
  const note = rows[0];
  if (note) {
    const patched = retitleBody(note.body, note.body_format, title);
    if (patched !== null) {
      statements.push({
        // The body was read outside this transaction, so the write is guarded on
        // it: a saveSessionNote that landed in between must keep its newer text
        // rather than be overwritten by a stale patch.
        sql: "UPDATE session_documents SET body = ?, updated_at = ? WHERE id = ? AND kind = 'note' AND deleted_at IS NULL AND body = ?",
        params: [patched, now, sessionId, note.body],
      });
    }
  }
  await executeTransaction(statements);
  captureNoteEditOnce(sessionId, "title");
}
