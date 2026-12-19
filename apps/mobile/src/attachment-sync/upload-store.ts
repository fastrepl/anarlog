import { execute, executeTransaction } from "@/db";
import { id, nowIso } from "@/lib/ids";

export const MOBILE_ATTACHMENT_DELETE_REFS_PREFIX =
  "mobile_attachment_delete_refs:";

export type MobileAttachmentUploadJob = {
  id: string;
  attachmentId: string;
  sessionId: string;
  workspaceId: string;
  expectedSha256: string;
  expectedSizeBytes: number;
  cacheId: string;
  attemptCount: number;
  cloudSyncEnabled: boolean;
  currentObjectKey: string;
  attachmentDeleted: boolean;
  localAvailability: "present" | "absent";
  localRelativePath: string;
  attachmentVersionMatches: boolean;
};

export type MobileAttachmentDeleteRefs = {
  attachmentRef: string;
  versionRef: string;
};

export type MobileAttachmentDeleteJob = {
  id: string;
  attachmentId: string;
  sessionId: string;
  workspaceId: string;
  expectedSha256: string;
  expectedSizeBytes: number;
  objectKey: string;
  attemptCount: number;
  attachmentRef: string;
  versionRef: string;
};

export type MobileAttachmentUploadEligibility =
  | "eligible"
  | "opted_out_or_deleted"
  | "version_changed";

export type MobileAttachmentUploadCompletion =
  | {
      readonly outcome: "committed";
      readonly objectKey: string;
    }
  | {
      readonly outcome: "orphaned_by_opt_out_or_delete";
      readonly objectKey: string;
      readonly deleteJobId: string | null;
      readonly deleteEnqueued: boolean;
      readonly reason: "opted_out" | "deleted";
    }
  | {
      readonly outcome: "superseded";
      readonly objectKey: string;
      readonly deleteJobId: string | null;
      readonly deleteEnqueued: boolean;
    };

type ReconcileRow = {
  id: string;
  session_id: string;
  workspace_id: string;
  sha256: string;
  size_bytes: number;
};

type JobRow = {
  id: string;
  attachment_id: string;
  session_id: string;
  workspace_id: string;
  expected_sha256: string;
  expected_size_bytes: number;
  cache_id: string;
  attempt_count: number;
  cloud_sync_enabled: number | boolean | null;
  current_object_key: string | null;
  attachment_deleted: number | boolean | null;
  local_availability: string | null;
  local_relative_path: string | null;
  attachment_version_matches: number | boolean | null;
};

type DeleteJobRow = {
  id: string;
  attachment_id: string;
  session_id: string;
  workspace_id: string;
  expected_sha256: string;
  expected_size_bytes: number;
  object_key: string;
  attempt_count: number;
  refs_json: string | null;
};

type AttachmentStateRow = {
  cloud_sync_enabled: number | boolean;
  deleted_at: string | null;
  source_type: string;
  sha256: string;
  size_bytes: number;
  local_availability: string | null;
};

const DEVICE_HOME_SQL =
  "SELECT json_extract(value_json, '$') FROM app_settings WHERE id = 'device_home_workspace_id'";
const ACTIVE_PHASES = "'preparing', 'ready', 'transferring', 'finalizing'";
const BLIND_REF_PATTERN = /^[A-Za-z0-9_-]{43}$/;

export function mobileAttachmentDeleteRefsKey(objectKey: string): string {
  return `${MOBILE_ATTACHMENT_DELETE_REFS_PREFIX}${objectKey}`;
}

export async function reconcileMobileAttachmentUploads(): Promise<number> {
  const rows = await execute<ReconcileRow>(`
    SELECT
      attachment.id,
      attachment.session_id,
      attachment.workspace_id,
      attachment.sha256,
      attachment.size_bytes
    FROM session_attachments AS attachment
    JOIN attachment_local_state AS local
      ON local.attachment_id = attachment.id
      AND local.availability = 'present'
    WHERE attachment.source_type IN ('session_audio', 'note_upload')
      AND attachment.deleted_at IS NULL
      AND attachment.cloud_sync_enabled = 1
      AND attachment.cloud_object_key = ''
      AND attachment.workspace_id IS NOT (${DEVICE_HOME_SQL})
      AND attachment.size_bytes > 0
      AND attachment.size_bytes <= 536870912
      AND length(attachment.sha256) = 64
      AND attachment.sha256 NOT GLOB '*[^0-9a-f]*'
      AND NOT EXISTS (
        SELECT 1 FROM attachment_transfer_jobs AS job
        WHERE job.attachment_id = attachment.id
          AND job.expected_sha256 = attachment.sha256
          AND job.expected_size_bytes = attachment.size_bytes
          AND job.direction = 'upload'
          AND job.phase <> 'completed'
      )
    ORDER BY attachment.updated_at, attachment.id
  `);
  if (rows.length === 0) return 0;

  const results = await executeTransaction(
    rows.map((row) => ({
      sql: `
        INSERT OR IGNORE INTO attachment_transfer_jobs (
          id, attachment_id, session_id, workspace_id, direction,
          expected_sha256, expected_size_bytes
        ) VALUES (?, ?, ?, ?, 'upload', ?, ?)
      `,
      params: [
        id(),
        row.id,
        row.session_id,
        row.workspace_id,
        row.sha256,
        row.size_bytes,
      ],
    })),
  );
  return results.reduce((total, count) => total + count, 0);
}

export async function resetInterruptedMobileAttachmentUploads(): Promise<number> {
  const now = nowIso();
  const [count = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET
          phase = 'retry_wait',
          attempt_count = attempt_count + 1,
          next_attempt_at = ?,
          last_error = 'The previous mobile transfer was interrupted.',
          updated_at = ?
        WHERE direction IN ('upload', 'delete')
          AND phase IN (${ACTIVE_PHASES})
      `,
      params: [now, now],
    },
  ]);
  return count;
}

export async function countDueMobileAttachmentUploads(): Promise<number> {
  const now = nowIso();
  const [row] = await execute<{ count: number }>(
    `
      SELECT COUNT(*) AS count
      FROM attachment_transfer_jobs AS job
      WHERE (
        job.direction = 'upload'
        OR (
          job.direction = 'delete'
          AND EXISTS (
            SELECT 1 FROM app_settings AS refs
            WHERE refs.id = ? || job.object_key
          )
        )
      )
        AND (
          job.phase IN (${ACTIVE_PHASES})
          OR (job.phase IN ('queued', 'retry_wait') AND job.next_attempt_at <= ?)
        )
    `,
    [MOBILE_ATTACHMENT_DELETE_REFS_PREFIX, now],
  );
  return Number(row?.count ?? 0);
}

export const MOBILE_ATTACHMENT_UPLOAD_PAUSED = "Attachment upload paused.";

export async function countFailedMobileAttachmentUploads(
  since = "",
): Promise<number> {
  const [row] = await execute<{ count: number }>(
    `
      SELECT COUNT(*) AS count
      FROM attachment_transfer_jobs
      WHERE direction = 'upload'
        AND updated_at >= ?
        AND (
          phase = 'failed'
          OR (phase = 'retry_wait' AND last_error NOT IN ('', ?))
        )
    `,
    [since, MOBILE_ATTACHMENT_UPLOAD_PAUSED],
  );
  return Number(row?.count ?? 0);
}

export async function claimNextMobileAttachmentUpload(): Promise<
  MobileAttachmentUploadJob | undefined
> {
  const now = nowIso();
  const [candidate] = await execute<{ id: string; attempt_count: number }>(
    `
      SELECT id, attempt_count
      FROM attachment_transfer_jobs
      WHERE direction = 'upload'
        AND phase IN ('queued', 'retry_wait')
        AND next_attempt_at <= ?
      ORDER BY next_attempt_at, created_at, id
      LIMIT 1
    `,
    [now],
  );
  if (!candidate) return undefined;

  const [claimed = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET
          phase = 'preparing',
          attempt_count = attempt_count + 1,
          last_attempt_at = ?,
          last_error = '',
          updated_at = ?
        WHERE id = ?
          AND direction = 'upload'
          AND attempt_count = ?
          AND phase IN ('queued', 'retry_wait')
          AND next_attempt_at <= ?
      `,
      params: [now, now, candidate.id, candidate.attempt_count, now],
    },
  ]);
  if (claimed !== 1) return undefined;

  const [row] = await execute<JobRow>(
    `
      SELECT
        job.id,
        job.attachment_id,
        job.session_id,
        job.workspace_id,
        job.expected_sha256,
        job.expected_size_bytes,
        job.cache_id,
        job.attempt_count,
        attachment.cloud_sync_enabled = 1
          AND attachment.workspace_id IS NOT (${DEVICE_HOME_SQL}) AS cloud_sync_enabled,
        attachment.cloud_object_key AS current_object_key,
        attachment.deleted_at IS NOT NULL AS attachment_deleted,
        COALESCE(local.availability, 'absent') AS local_availability,
        COALESCE(local.relative_path, '') AS local_relative_path,
        (
          attachment.sha256 = job.expected_sha256
          AND attachment.size_bytes = job.expected_size_bytes
        ) AS attachment_version_matches
      FROM attachment_transfer_jobs AS job
      LEFT JOIN session_attachments AS attachment
        ON attachment.id = job.attachment_id
      LEFT JOIN attachment_local_state AS local
        ON local.attachment_id = job.attachment_id
      WHERE job.id = ?
        AND job.attempt_count = ?
        AND job.direction = 'upload'
        AND job.phase = 'preparing'
      LIMIT 1
    `,
    [candidate.id, candidate.attempt_count + 1],
  );
  return row ? parseJob(row) : undefined;
}

export async function claimNextMobileAttachmentDelete(): Promise<
  MobileAttachmentDeleteJob | undefined
> {
  const now = nowIso();
  const [candidate] = await execute<{ id: string; attempt_count: number }>(
    `
      SELECT job.id, job.attempt_count
      FROM attachment_transfer_jobs AS job
      JOIN app_settings AS refs
        ON refs.id = ? || job.object_key
      WHERE job.direction = 'delete'
        AND job.object_key <> ''
        AND job.phase IN ('queued', 'retry_wait')
        AND job.next_attempt_at <= ?
      ORDER BY job.next_attempt_at, job.created_at, job.id
      LIMIT 1
    `,
    [MOBILE_ATTACHMENT_DELETE_REFS_PREFIX, now],
  );
  if (!candidate) return undefined;

  const [claimed = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET
          phase = 'finalizing',
          attempt_count = attempt_count + 1,
          last_attempt_at = ?,
          last_error = '',
          updated_at = ?
        WHERE id = ?
          AND direction = 'delete'
          AND attempt_count = ?
          AND phase IN ('queued', 'retry_wait')
          AND next_attempt_at <= ?
      `,
      params: [now, now, candidate.id, candidate.attempt_count, now],
    },
  ]);
  if (claimed !== 1) return undefined;

  const [row] = await execute<DeleteJobRow>(
    `
      SELECT
        job.id,
        job.attachment_id,
        job.session_id,
        job.workspace_id,
        job.expected_sha256,
        job.expected_size_bytes,
        job.object_key,
        job.attempt_count,
        refs.value_json AS refs_json
      FROM attachment_transfer_jobs AS job
      LEFT JOIN app_settings AS refs
        ON refs.id = ? || job.object_key
      WHERE job.id = ?
        AND job.attempt_count = ?
        AND job.direction = 'delete'
        AND job.phase = 'finalizing'
      LIMIT 1
    `,
    [
      MOBILE_ATTACHMENT_DELETE_REFS_PREFIX,
      candidate.id,
      candidate.attempt_count + 1,
    ],
  );
  if (!row) return undefined;

  const refs = parseDeleteRefs(row.refs_json);
  if (!refs) {
    await failMobileAttachmentDelete(
      {
        id: row.id,
        attachmentId: row.attachment_id,
        sessionId: row.session_id,
        workspaceId: row.workspace_id,
        expectedSha256: row.expected_sha256,
        expectedSizeBytes: Number(row.expected_size_bytes),
        objectKey: row.object_key,
        attemptCount: Number(row.attempt_count),
        attachmentRef: "",
        versionRef: "",
      },
      "Attachment delete metadata is invalid.",
    );
    return undefined;
  }

  return {
    id: row.id,
    attachmentId: row.attachment_id,
    sessionId: row.session_id,
    workspaceId: row.workspace_id,
    expectedSha256: row.expected_sha256,
    expectedSizeBytes: Number(row.expected_size_bytes),
    objectKey: row.object_key,
    attemptCount: Number(row.attempt_count),
    attachmentRef: refs.attachmentRef,
    versionRef: refs.versionRef,
  };
}

export async function isMobileAttachmentDeleteStillOrphaned(
  job: MobileAttachmentDeleteJob,
): Promise<boolean> {
  const [row] = await execute<{ referenced: number | boolean }>(
    `
      SELECT EXISTS(
        SELECT 1 FROM session_attachments AS attachment
        WHERE attachment.id = ?
          AND attachment.session_id = ?
          AND attachment.workspace_id = ?
          AND attachment.cloud_sync_enabled = 1
          AND attachment.deleted_at IS NULL
          AND attachment.cloud_object_key = ?
      ) AS referenced
    `,
    [job.attachmentId, job.sessionId, job.workspaceId, job.objectKey],
  );
  return !row?.referenced;
}

export async function completeMobileAttachmentDelete(
  job: MobileAttachmentDeleteJob,
): Promise<void> {
  const now = nowIso();
  const [completed = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
        WHERE id = ?
          AND attempt_count = ?
          AND direction = 'delete'
          AND phase IN (${ACTIVE_PHASES})
      `,
      params: [now, now, job.id, job.attemptCount],
      expectedRowsAffected: 1,
    },
    {
      sql: `
        DELETE FROM app_settings
        WHERE id = ?
          AND NOT EXISTS (
            SELECT 1 FROM attachment_transfer_jobs
            WHERE direction = 'delete'
              AND object_key = ?
              AND phase <> 'completed'
          )
      `,
      params: [mobileAttachmentDeleteRefsKey(job.objectKey), job.objectKey],
    },
  ]);
  if (completed !== 1) {
    throw new Error("Attachment delete is no longer active");
  }
}

export async function retryMobileAttachmentDelete(
  job: MobileAttachmentDeleteJob,
  message: string,
  retryAt: Date,
): Promise<void> {
  const now = nowIso();
  await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'retry_wait', next_attempt_at = ?, last_error = ?, updated_at = ?
        WHERE id = ? AND attempt_count = ? AND direction = 'delete'
          AND phase <> 'completed'
      `,
      params: [
        retryAt.toISOString(),
        message.slice(0, 2048),
        now,
        job.id,
        job.attemptCount,
      ],
    },
  ]);
}

export async function failMobileAttachmentDelete(
  job: MobileAttachmentDeleteJob,
  message: string,
): Promise<void> {
  await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'failed', last_error = ?, updated_at = ?
        WHERE id = ? AND attempt_count = ? AND direction = 'delete'
          AND phase <> 'completed'
      `,
      params: [message.slice(0, 2048), nowIso(), job.id, job.attemptCount],
    },
    {
      sql: `
        DELETE FROM app_settings
        WHERE id = ?
          AND NOT EXISTS (
            SELECT 1 FROM attachment_transfer_jobs
            WHERE direction = 'delete'
              AND object_key = ?
              AND phase IN ('queued', 'preparing', 'ready', 'transferring', 'finalizing', 'retry_wait')
          )
      `,
      params: [mobileAttachmentDeleteRefsKey(job.objectKey), job.objectKey],
    },
  ]);
}

export async function setMobileAttachmentUploadReservation(
  job: MobileAttachmentUploadJob,
  input: { objectId: string; objectKey: string },
): Promise<void> {
  await updateJob(
    job,
    "preparing",
    ["remote_object_id = ?", "object_key = ?"],
    [input.objectId, input.objectKey],
  );
}

export async function markMobileAttachmentUploadPhase(
  job: MobileAttachmentUploadJob,
  phase: "transferring" | "finalizing",
): Promise<void> {
  await updateJob(job, phase, [], []);
}

export async function inspectMobileAttachmentUploadEligibility(
  job: MobileAttachmentUploadJob,
): Promise<MobileAttachmentUploadEligibility> {
  const [row] = await execute<AttachmentStateRow>(
    `
      SELECT
        attachment.cloud_sync_enabled = 1
          AND attachment.workspace_id IS NOT (${DEVICE_HOME_SQL}) AS cloud_sync_enabled,
        attachment.deleted_at,
        attachment.source_type,
        attachment.sha256,
        attachment.size_bytes,
        COALESCE(local.availability, 'absent') AS local_availability
      FROM session_attachments AS attachment
      LEFT JOIN attachment_local_state AS local
        ON local.attachment_id = attachment.id
      WHERE attachment.id = ?
        AND attachment.session_id = ?
        AND attachment.workspace_id = ?
      LIMIT 1
    `,
    [job.attachmentId, job.sessionId, job.workspaceId],
  );
  if (!row || row.deleted_at !== null || !row.cloud_sync_enabled) {
    return "opted_out_or_deleted";
  }
  if (
    (row.source_type !== "session_audio" &&
      row.source_type !== "note_upload") ||
    row.local_availability !== "present" ||
    row.sha256 !== job.expectedSha256 ||
    Number(row.size_bytes) !== job.expectedSizeBytes
  ) {
    return "version_changed";
  }
  return "eligible";
}

export async function currentMobileAttachmentUploadVersion(
  job: MobileAttachmentUploadJob,
): Promise<boolean> {
  return (await inspectMobileAttachmentUploadEligibility(job)) === "eligible";
}

export async function completeMobileAttachmentUpload(
  job: MobileAttachmentUploadJob,
  objectKey: string,
  refs?: MobileAttachmentDeleteRefs,
): Promise<MobileAttachmentUploadCompletion> {
  const now = nowIso();
  const deleteJobId = id();
  const statements: Array<{
    sql: string;
    params: unknown[];
    expectedRowsAffected?: number;
  }> = [
    {
      sql: `
        UPDATE session_attachments
        SET storage_kind = 'private_cloud', cloud_object_key = ?, updated_at = ?
        WHERE id = ?
          AND session_id = ?
          AND workspace_id = ?
          AND source_type IN ('session_audio', 'note_upload')
          AND sha256 = ?
          AND size_bytes = ?
          AND cloud_sync_enabled = 1
          AND deleted_at IS NULL
          AND EXISTS (
            SELECT 1 FROM attachment_transfer_jobs AS job
            WHERE job.id = ?
              AND job.attempt_count = ?
              AND job.direction = 'upload'
              AND job.phase IN (${ACTIVE_PHASES})
          )
      `,
      params: [
        objectKey,
        now,
        job.attachmentId,
        job.sessionId,
        job.workspaceId,
        job.expectedSha256,
        job.expectedSizeBytes,
        job.id,
        job.attemptCount,
      ],
    },
    {
      sql: `
        INSERT OR IGNORE INTO attachment_transfer_jobs (
          id, attachment_id, session_id, workspace_id, direction,
          expected_sha256, expected_size_bytes, object_key
        )
        SELECT
          ?, job.attachment_id, job.session_id, job.workspace_id,
          'delete', job.expected_sha256, job.expected_size_bytes, ?
        FROM attachment_transfer_jobs AS job
        WHERE job.id = ?
          AND job.attempt_count = ?
          AND job.direction = 'upload'
          AND job.phase IN (${ACTIVE_PHASES})
          AND NOT EXISTS (
            SELECT 1 FROM session_attachments AS attachment
            WHERE attachment.id = job.attachment_id
              AND attachment.session_id = job.session_id
              AND attachment.workspace_id = job.workspace_id
              AND attachment.source_type IN ('session_audio', 'note_upload')
              AND attachment.sha256 = job.expected_sha256
              AND attachment.size_bytes = job.expected_size_bytes
              AND attachment.cloud_sync_enabled = 1
              AND attachment.deleted_at IS NULL
              AND attachment.cloud_object_key = ?
          )
      `,
      params: [deleteJobId, objectKey, job.id, job.attemptCount, objectKey],
    },
  ];

  if (refs) {
    statements.push({
      sql: `
        INSERT INTO app_settings (id, value_json, updated_at)
        SELECT ?, ?, ?
        WHERE EXISTS (
          SELECT 1 FROM attachment_transfer_jobs
          WHERE direction = 'delete'
            AND object_key = ?
            AND phase <> 'completed'
        )
        ON CONFLICT(id) DO UPDATE SET
          value_json = excluded.value_json,
          updated_at = excluded.updated_at
      `,
      params: [
        mobileAttachmentDeleteRefsKey(objectKey),
        JSON.stringify({
          attachmentRef: refs.attachmentRef,
          versionRef: refs.versionRef,
        }),
        now,
        objectKey,
      ],
    });
  }

  statements.push(completedStatement(job, now));

  const results = await executeTransaction(statements);
  const updated = results[0] ?? 0;
  const deleteEnqueued = (results[1] ?? 0) === 1;
  const completed = results.at(-1) ?? 0;
  if (completed !== 1) {
    throw new Error("Attachment upload is no longer active");
  }
  if (updated === 1) {
    return {
      outcome: "committed",
      objectKey,
    };
  }

  let resolvedDeleteJobId: string | null = deleteEnqueued ? deleteJobId : null;
  if (!resolvedDeleteJobId) {
    const [existingDelete] = await execute<{ id: string }>(
      `
        SELECT id
        FROM attachment_transfer_jobs
        WHERE direction = 'delete'
          AND object_key = ?
          AND phase <> 'completed'
        LIMIT 1
      `,
      [objectKey],
    );
    resolvedDeleteJobId = existingDelete?.id ?? null;
  }

  const [attachment] = await execute<{
    cloud_sync_enabled: number | boolean;
    deleted_at: string | null;
  }>(
    `
      SELECT cloud_sync_enabled, deleted_at
      FROM session_attachments
      WHERE id = ?
        AND session_id = ?
        AND workspace_id = ?
      LIMIT 1
    `,
    [job.attachmentId, job.sessionId, job.workspaceId],
  );
  if (!attachment || attachment.deleted_at !== null) {
    return {
      outcome: "orphaned_by_opt_out_or_delete",
      objectKey,
      deleteJobId: resolvedDeleteJobId,
      deleteEnqueued,
      reason: "deleted",
    };
  }
  if (!attachment.cloud_sync_enabled) {
    return {
      outcome: "orphaned_by_opt_out_or_delete",
      objectKey,
      deleteJobId: resolvedDeleteJobId,
      deleteEnqueued,
      reason: "opted_out",
    };
  }
  return {
    outcome: "superseded",
    objectKey,
    deleteJobId: resolvedDeleteJobId,
    deleteEnqueued,
  };
}

export async function completeMobileAttachmentUploadWithoutTransfer(
  job: MobileAttachmentUploadJob,
): Promise<void> {
  const [completed = 0] = await executeTransaction([
    completedStatement(job, nowIso()),
  ]);
  if (completed !== 1) {
    throw new Error("Attachment upload is no longer active");
  }
}

export async function retryMobileAttachmentUpload(
  job: MobileAttachmentUploadJob,
  message: string,
  retryAt: Date,
): Promise<void> {
  const now = nowIso();
  await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'retry_wait', next_attempt_at = ?, last_error = ?, updated_at = ?
        WHERE id = ? AND attempt_count = ? AND direction = 'upload'
          AND phase <> 'completed'
      `,
      params: [
        retryAt.toISOString(),
        message.slice(0, 2048),
        now,
        job.id,
        job.attemptCount,
      ],
    },
  ]);
}

export async function failMobileAttachmentUpload(
  job: MobileAttachmentUploadJob,
  message: string,
): Promise<void> {
  await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'failed', last_error = ?, updated_at = ?
        WHERE id = ? AND attempt_count = ? AND direction = 'upload'
          AND phase <> 'completed'
      `,
      params: [message.slice(0, 2048), nowIso(), job.id, job.attemptCount],
    },
  ]);
}

export async function requeueMobileAttachmentUpload(
  attachmentId: string,
): Promise<number> {
  const now = nowIso();
  const [count = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET phase = 'retry_wait', next_attempt_at = ?, last_error = '', updated_at = ?
        WHERE attachment_id = ?
          AND direction = 'upload'
          AND phase IN ('failed', 'retry_wait')
          AND EXISTS (
            SELECT 1 FROM session_attachments AS attachment
            WHERE attachment.id = attachment_transfer_jobs.attachment_id
              AND attachment.sha256 = attachment_transfer_jobs.expected_sha256
              AND attachment.size_bytes = attachment_transfer_jobs.expected_size_bytes
              AND attachment.deleted_at IS NULL
              AND attachment.cloud_sync_enabled = 1
          )
      `,
      params: [now, now, attachmentId],
    },
  ]);
  return count;
}

async function updateJob(
  job: MobileAttachmentUploadJob,
  phase: "preparing" | "transferring" | "finalizing",
  assignments: string[],
  values: Array<string | number>,
) {
  const [count = 0] = await executeTransaction([
    {
      sql: `
        UPDATE attachment_transfer_jobs
        SET ${[...assignments, "phase = ?", "updated_at = ?"].join(", ")}
        WHERE id = ? AND attempt_count = ? AND direction = 'upload'
          AND phase <> 'completed'
      `,
      params: [...values, phase, nowIso(), job.id, job.attemptCount],
    },
  ]);
  if (count !== 1) throw new Error("Attachment upload is no longer active");
}

function completedStatement(job: MobileAttachmentUploadJob, now: string) {
  return {
    sql: `
      UPDATE attachment_transfer_jobs
      SET phase = 'completed', completed_at = ?, updated_at = ?, last_error = ''
      WHERE id = ? AND attempt_count = ? AND direction = 'upload'
        AND phase IN (${ACTIVE_PHASES})
    `,
    params: [now, now, job.id, job.attemptCount],
    expectedRowsAffected: 1,
  };
}

function parseDeleteRefs(
  valueJson: string | null,
): MobileAttachmentDeleteRefs | null {
  if (!valueJson) return null;
  try {
    const parsed: unknown = JSON.parse(valueJson);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return null;
    }
    const record = parsed as Record<string, unknown>;
    if (
      typeof record.attachmentRef !== "string" ||
      !BLIND_REF_PATTERN.test(record.attachmentRef) ||
      typeof record.versionRef !== "string" ||
      !BLIND_REF_PATTERN.test(record.versionRef)
    ) {
      return null;
    }
    return {
      attachmentRef: record.attachmentRef,
      versionRef: record.versionRef,
    };
  } catch {
    return null;
  }
}

function parseJob(row: JobRow): MobileAttachmentUploadJob {
  return {
    id: row.id,
    attachmentId: row.attachment_id,
    sessionId: row.session_id,
    workspaceId: row.workspace_id,
    expectedSha256: row.expected_sha256,
    expectedSizeBytes: Number(row.expected_size_bytes),
    cacheId: row.cache_id,
    attemptCount: Number(row.attempt_count),
    cloudSyncEnabled: Boolean(row.cloud_sync_enabled),
    currentObjectKey: row.current_object_key ?? "",
    attachmentDeleted: Boolean(row.attachment_deleted),
    localAvailability:
      row.local_availability === "present" ? "present" : "absent",
    localRelativePath: row.local_relative_path ?? "",
    attachmentVersionMatches: Boolean(row.attachment_version_matches),
  };
}

export const mobileAttachmentUploadStore = {
  reconcile: reconcileMobileAttachmentUploads,
  resetInterrupted: resetInterruptedMobileAttachmentUploads,
  claimNext: claimNextMobileAttachmentUpload,
  claimNextDelete: claimNextMobileAttachmentDelete,
  isDeleteStillOrphaned: isMobileAttachmentDeleteStillOrphaned,
  completeDelete: completeMobileAttachmentDelete,
  retryDelete: retryMobileAttachmentDelete,
  failDelete: failMobileAttachmentDelete,
  setReservation: setMobileAttachmentUploadReservation,
  markPhase: markMobileAttachmentUploadPhase,
  inspectEligibility: inspectMobileAttachmentUploadEligibility,
  isCurrentVersion: currentMobileAttachmentUploadVersion,
  complete: completeMobileAttachmentUpload,
  completeWithoutTransfer: completeMobileAttachmentUploadWithoutTransfer,
  retry: retryMobileAttachmentUpload,
  requeue: requeueMobileAttachmentUpload,
  fail: failMobileAttachmentUpload,
};
