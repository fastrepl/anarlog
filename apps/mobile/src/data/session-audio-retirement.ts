import { File, Paths } from "expo-file-system";

import {
  hasActiveSessionAudioReader,
  onSessionAudioReaderReleased,
} from "@/audio/audio-file-readers";
import { execute, executeTransaction } from "@/db";
import { nowIso } from "@/lib/ids";

import { PENDING_TRANSCRIPTION_CONTINUATION_PREFIX } from "./audio-catalog-model";

export const RETIRED_SESSION_AUDIO_PREFIX = "mobile_retired_session_audio:";

const ACTIVE_UPLOAD_PHASES =
  "'preparing', 'ready', 'transferring', 'finalizing'";

type RetiredSessionAudioEntry = {
  filename: string;
  sha256?: string;
  sizeBytes?: number;
};

type SessionRetirementStateRow = {
  retired_json: string | null;
  catalog_relative_path: string | null;
  attachment_relative_path: string | null;
  pending_filename: string | null;
  continuation_filename: string | null;
};

type ActiveUploadVersionRow = {
  expected_sha256: string;
  expected_size_bytes: number;
};

function isSafeSessionAudioFilename(filename: string): boolean {
  return (
    filename.length > 0 &&
    filename.length <= 255 &&
    filename !== "." &&
    filename !== ".." &&
    !filename.includes("\0") &&
    !/[/\\]/.test(filename)
  );
}

function parseRetiredEntries(
  valueJson: string | null | undefined,
): RetiredSessionAudioEntry[] {
  if (!valueJson) return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(valueJson);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const entries: RetiredSessionAudioEntry[] = [];
  for (const item of parsed) {
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const record = item as Record<string, unknown>;
    if (
      typeof record.filename !== "string" ||
      !isSafeSessionAudioFilename(record.filename)
    ) {
      continue;
    }
    const sha256 =
      typeof record.sha256 === "string" && /^[0-9a-f]{64}$/.test(record.sha256)
        ? record.sha256
        : undefined;
    const sizeBytes =
      typeof record.sizeBytes === "number" &&
      Number.isSafeInteger(record.sizeBytes) &&
      record.sizeBytes > 0
        ? record.sizeBytes
        : undefined;
    entries.push({
      filename: record.filename,
      ...(sha256 ? { sha256 } : {}),
      ...(sizeBytes ? { sizeBytes } : {}),
    });
  }
  return entries;
}

export function recordSupersededSessionAudioStatement(
  sessionId: string,
  newFilename: string,
  now: string,
) {
  const attachmentId = `session-audio:${sessionId}`;
  return {
    sql: `
      INSERT INTO app_settings (id, value_json, updated_at)
      SELECT
        '${RETIRED_SESSION_AUDIO_PREFIX}' || attachment.session_id,
        CASE
          WHEN EXISTS (
            SELECT 1
            FROM json_each(
              CASE
                WHEN json_valid(existing.value_json) AND json_type(existing.value_json) = 'array'
                THEN existing.value_json
                ELSE '[]'
              END
            )
            WHERE json_extract(value, '$.filename') = local_state.relative_path
              AND COALESCE(json_extract(value, '$.sha256'), '') = attachment.sha256
              AND COALESCE(json_extract(value, '$.sizeBytes'), 0) = attachment.size_bytes
          )
          THEN existing.value_json
          ELSE json_insert(
            CASE
              WHEN json_valid(existing.value_json) AND json_type(existing.value_json) = 'array'
              THEN existing.value_json
              ELSE '[]'
            END,
            '$[#]',
            json_object(
              'filename', local_state.relative_path,
              'sha256', attachment.sha256,
              'sizeBytes', attachment.size_bytes
            )
          )
        END,
        ?
      FROM session_attachments AS attachment
      JOIN attachment_local_state AS local_state
        ON local_state.attachment_id = attachment.id
      LEFT JOIN app_settings AS existing
        ON existing.id = '${RETIRED_SESSION_AUDIO_PREFIX}' || attachment.session_id
      WHERE attachment.id = ?
        AND attachment.session_id = ?
        AND attachment.deleted_at IS NULL
        AND local_state.relative_path <> ''
        AND local_state.relative_path <> ?
      ON CONFLICT(id) DO UPDATE SET
        value_json = excluded.value_json,
        updated_at = excluded.updated_at
    `,
    params: [now, attachmentId, sessionId, newFilename] as unknown[],
  };
}

export function recordRetiredSessionAudioFilenameStatement(
  sessionId: string,
  retiredFilename: string,
  now: string,
) {
  const settingsId = `${RETIRED_SESSION_AUDIO_PREFIX}${sessionId}`;
  return {
    sql: `
      INSERT INTO app_settings (id, value_json, updated_at)
      SELECT
        ?,
        CASE
          WHEN EXISTS (
            SELECT 1
            FROM json_each(
              CASE
                WHEN json_valid(existing.value_json) AND json_type(existing.value_json) = 'array'
                THEN existing.value_json
                ELSE '[]'
              END
            )
            WHERE json_extract(value, '$.filename') = ?
          )
          THEN existing.value_json
          ELSE json_insert(
            CASE
              WHEN json_valid(existing.value_json) AND json_type(existing.value_json) = 'array'
              THEN existing.value_json
              ELSE '[]'
            END,
            '$[#]',
            json_object('filename', ?)
          )
        END,
        ?
      FROM sessions
      LEFT JOIN app_settings AS existing
        ON existing.id = ?
      WHERE sessions.id = ?
        AND sessions.deleted_at IS NULL
      ON CONFLICT(id) DO UPDATE SET
        value_json = excluded.value_json,
        updated_at = excluded.updated_at
    `,
    params: [
      settingsId,
      retiredFilename,
      retiredFilename,
      now,
      settingsId,
      sessionId,
    ] as unknown[],
  };
}

export function removeRetiredSessionAudioFilenamesStatements(
  sessionId: string,
  filenames: string[],
  now: string,
) {
  const settingsId = `${RETIRED_SESSION_AUDIO_PREFIX}${sessionId}`;
  return [
    {
      sql: `
        UPDATE app_settings
        SET value_json = COALESCE((
          SELECT json_group_array(json(entry.value))
          FROM json_each(app_settings.value_json) AS entry
          WHERE json_extract(entry.value, '$.filename') NOT IN (
            SELECT value FROM json_each(?)
          )
        ), '[]'),
        updated_at = ?
        WHERE id = ?
          AND json_valid(value_json)
          AND json_type(value_json) = 'array'
      `,
      params: [JSON.stringify(filenames), now, settingsId] as unknown[],
    },
    {
      sql: "DELETE FROM app_settings WHERE id = ? AND value_json = '[]'",
      params: [settingsId] as unknown[],
    },
  ];
}

export function completeSupersededUnstartedUploadJobsStatement(
  attachmentId: string,
  sha256: string,
  sizeBytes: number,
  now: string,
) {
  return {
    sql: `
      UPDATE attachment_transfer_jobs
      SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
      WHERE attachment_id = ?
        AND direction = 'upload'
        AND phase IN ('queued', 'retry_wait', 'failed')
        AND cache_id = ''
        AND (expected_sha256 <> ? OR expected_size_bytes <> ?)
    `,
    params: [now, now, attachmentId, sha256, sizeBytes] as unknown[],
  };
}

const SESSION_RETIREMENT_STATE_SQL = `
SELECT
  retired.value_json AS retired_json,
  (
    SELECT local_state.relative_path
    FROM session_attachments AS attachment
    JOIN attachment_local_state AS local_state
      ON local_state.attachment_id = attachment.id
    WHERE attachment.id = ?
      AND attachment.session_id = ?
      AND attachment.deleted_at IS NULL
    LIMIT 1
  ) AS catalog_relative_path,
  (
    SELECT attachment.relative_path
    FROM session_attachments AS attachment
    WHERE attachment.id = ?
      AND attachment.session_id = ?
      AND attachment.deleted_at IS NULL
    LIMIT 1
  ) AS attachment_relative_path,
  (
    SELECT json_extract(value_json, '$.filename')
    FROM app_settings
    WHERE id = ?
  ) AS pending_filename,
  (
    SELECT json_extract(value_json, '$.filename')
    FROM app_settings
    WHERE id = ?
  ) AS continuation_filename
FROM app_settings AS retired
WHERE retired.id = ?
`;

const ACTIVE_UPLOAD_VERSIONS_SQL = `
SELECT expected_sha256, expected_size_bytes
FROM attachment_transfer_jobs
WHERE attachment_id = ?
  AND direction = 'upload'
  AND phase IN (${ACTIVE_UPLOAD_PHASES})
`;

async function performRetirementPass(sessionId: string): Promise<number> {
  const settingsId = `${RETIRED_SESSION_AUDIO_PREFIX}${sessionId}`;
  const attachmentId = `session-audio:${sessionId}`;
  const [state] = await execute<SessionRetirementStateRow>(
    SESSION_RETIREMENT_STATE_SQL,
    [
      attachmentId,
      sessionId,
      attachmentId,
      sessionId,
      `mobile_capture_pending:${sessionId}`,
      `${PENDING_TRANSCRIPTION_CONTINUATION_PREFIX}${sessionId}`,
      settingsId,
    ],
  );
  if (!state) return 0;

  const entries = parseRetiredEntries(state.retired_json);
  if (entries.length === 0) {
    await executeTransaction([
      {
        sql: "DELETE FROM app_settings WHERE id = ?",
        params: [settingsId],
      },
    ]);
    return 0;
  }

  const activeUploads = await execute<ActiveUploadVersionRow>(
    ACTIVE_UPLOAD_VERSIONS_SQL,
    [attachmentId],
  );

  const entriesByFilename = new Map<string, RetiredSessionAudioEntry[]>();
  for (const entry of entries) {
    const group = entriesByFilename.get(entry.filename) ?? [];
    group.push(entry);
    entriesByFilename.set(entry.filename, group);
  }

  const protectedFilenames = new Set(
    [
      state.catalog_relative_path,
      state.attachment_relative_path,
      state.pending_filename,
      state.continuation_filename,
    ].filter((value): value is string => Boolean(value)),
  );

  const retiredFilenames: string[] = [];
  let deletedFiles = 0;

  for (const [filename, versions] of entriesByFilename) {
    if (protectedFilenames.has(filename)) continue;
    const referencedByActiveUpload = versions.some(
      (entry) =>
        Boolean(entry.sha256) &&
        Boolean(entry.sizeBytes) &&
        activeUploads.some(
          (job) =>
            job.expected_sha256 === entry.sha256 &&
            Number(job.expected_size_bytes) === entry.sizeBytes,
        ),
    );
    if (referencedByActiveUpload) continue;
    // Check in-memory readers synchronously right before deletion so no reader
    // can acquire this path between the check and unlink.
    if (hasActiveSessionAudioReader(sessionId, filename)) continue;

    const file = new File(Paths.document, "sessions", sessionId, filename);
    if (file.exists) {
      try {
        file.delete();
        deletedFiles += 1;
      } catch {
        continue;
      }
    }
    retiredFilenames.push(filename);
  }

  if (retiredFilenames.length > 0) {
    await executeTransaction(
      removeRetiredSessionAudioFilenamesStatements(
        sessionId,
        retiredFilenames,
        nowIso(),
      ),
    );
  }

  return deletedFiles;
}

const inflightRetirements = new Map<string, Promise<number>>();
const pendingRerun = new Set<string>();

export function retireSupersededSessionAudio(
  sessionId: string,
): Promise<number> {
  const existing = inflightRetirements.get(sessionId);
  if (existing) {
    pendingRerun.add(sessionId);
    return existing;
  }
  const task = (async () => {
    let totalDeleted = 0;
    do {
      pendingRerun.delete(sessionId);
      totalDeleted += await performRetirementPass(sessionId);
    } while (pendingRerun.has(sessionId));
    return totalDeleted;
  })().finally(() => {
    inflightRetirements.delete(sessionId);
  });
  inflightRetirements.set(sessionId, task);
  return task;
}

export async function retireAllSupersededSessionAudio(): Promise<number> {
  const rows = await execute<{ id: string }>(
    "SELECT id FROM app_settings WHERE id LIKE ?",
    [`${RETIRED_SESSION_AUDIO_PREFIX}%`],
  );
  let deleted = 0;
  for (const row of rows) {
    if (!row.id.startsWith(RETIRED_SESSION_AUDIO_PREFIX)) continue;
    const sessionId = row.id.slice(RETIRED_SESSION_AUDIO_PREFIX.length);
    if (!sessionId) continue;
    deleted += await retireSupersededSessionAudio(sessionId);
  }
  return deleted;
}

onSessionAudioReaderReleased((sessionId) => {
  void retireSupersededSessionAudio(sessionId).catch(() => {});
});
