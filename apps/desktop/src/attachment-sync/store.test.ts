import { createRequire } from "node:module";
import type { SQLInputValue } from "node:sqlite";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { DatabaseSync } = createRequire(import.meta.url)(
  "node:sqlite",
) as typeof import("node:sqlite");

const mocks = vi.hoisted(() => ({
  execute: vi.fn(),
  executeTransaction: vi.fn(),
  enqueueDatabaseWrite: vi.fn(
    async (_key: string, write: () => Promise<number[]>) => write(),
  ),
}));

vi.mock("~/db", () => ({
  executeTransaction: mocks.executeTransaction,
  liveQueryClient: { execute: mocks.execute },
}));

vi.mock("~/db/write-queue", () => ({
  enqueueDatabaseWrite: mocks.enqueueDatabaseWrite,
}));

vi.mock("~/shared/utils", () => ({
  id: vi.fn(() => "new-job-id"),
}));

import {
  claimNextAttachmentTransferJob,
  completeCancelledAttachmentTransferDelete,
  completeUpload,
  deferAttachmentTransferDeleteForPreservation,
  failAttachmentTransferJob,
  markPhase,
  prepareAttachmentTransferDelete,
  reconcileAttachmentTransferJobs,
  recoverInterruptedAttachmentTransfers,
  resetProcessLocalAttachmentTransferAttempts,
  retryAttachmentTransferJob,
  type AttachmentTransferJob,
} from "./store";

const job: AttachmentTransferJob = {
  id: "job-1",
  attachmentId: "attachment-1",
  sessionId: "session-1",
  workspaceId: "workspace-1",
  direction: "upload",
  expectedSha256: "a".repeat(64),
  expectedSizeBytes: 42,
  ciphertextSha256: "",
  ciphertextSizeBytes: 0,
  remoteObjectId: "",
  objectKey: "",
  cacheId: "cache-1",
  phase: "preparing",
  attemptCount: 7,
  cloudSyncEnabled: true,
  currentObjectKey: "",
  attachmentDeleted: false,
  localAvailability: "present",
  attachmentVersionMatches: true,
};

const deleteJob = (overrides: Partial<AttachmentTransferJob> = {}) => ({
  ...job,
  direction: "delete" as const,
  objectKey: "owner/object.anb1",
  ...overrides,
});

describe("attachment transfer reconciliation", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.executeTransaction.mockResolvedValue([1, 1]);
  });

  it("supersedes a stale failed download before inserting its replacement", async () => {
    mocks.execute
      .mockResolvedValueOnce([
        {
          id: "attachment-1",
          session_id: "session-1",
          workspace_id: "workspace-1",
          sha256: "a".repeat(64),
          size_bytes: 42,
          cloud_object_key: "owner/current.anb1",
          cloud_sync_enabled: 1,
          deleted_at: null,
          local_availability: "absent",
        },
      ])
      .mockResolvedValueOnce([{ id: "stale-download-job", attempt_count: 4 }]);

    await expect(reconcileAttachmentTransferJobs()).resolves.toBe(2);

    const statements = mocks.executeTransaction.mock.calls[0]![0];
    expect(statements).toHaveLength(2);
    expect(statements[0].sql).toContain("phase = 'completed'");
    expect(statements[0].sql).toContain(
      "attachment.cloud_object_key = job.object_key",
    );
    expect(statements[0].params[2]).toBe("stale-download-job");
    expect(statements[0].params[3]).toBe(4);
    expect(statements[1].sql).toContain("INSERT OR IGNORE");
    expect(statements[1].params).toEqual([
      "new-job-id",
      "attachment-1",
      "session-1",
      "workspace-1",
      "download",
      "a".repeat(64),
      42,
      "owner/current.anb1",
    ]);
  });

  it("retires obsolete failed downloads even when no replacement is needed", async () => {
    mocks.execute
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([
        { id: "obsolete-download-job", attempt_count: 2 },
      ]);
    mocks.executeTransaction.mockResolvedValueOnce([1]);

    await expect(reconcileAttachmentTransferJobs()).resolves.toBe(1);

    const statements = mocks.executeTransaction.mock.calls[0]![0];
    expect(statements).toHaveLength(1);
    expect(statements[0].params[2]).toBe("obsolete-download-job");
  });

  it("downloads a disabled cloud-only attachment before deleting its backup", async () => {
    mocks.execute
      .mockResolvedValueOnce([
        {
          id: "attachment-1",
          session_id: "session-1",
          workspace_id: "workspace-1",
          sha256: "a".repeat(64),
          size_bytes: 42,
          cloud_object_key: "owner/current.anb1",
          cloud_sync_enabled: 0,
          deleted_at: null,
          local_availability: "absent",
        },
      ])
      .mockResolvedValueOnce([]);
    mocks.executeTransaction.mockResolvedValueOnce([1]);

    await reconcileAttachmentTransferJobs();

    const [statement] = mocks.executeTransaction.mock.calls[0]![0];
    expect(statement.params[4]).toBe("download");
    expect(statement.params[7]).toBe("owner/current.anb1");
  });

  it("scopes session_audio retention exclusion to matching absent_sha256 so newer cloud recordings hydrate", async () => {
    const db = new DatabaseSync(":memory:");
    db.exec(`
      CREATE TABLE session_attachments (
        id TEXT PRIMARY KEY NOT NULL,
        workspace_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        size_bytes INTEGER NOT NULL,
        cloud_object_key TEXT NOT NULL DEFAULT '',
        cloud_sync_enabled INTEGER NOT NULL DEFAULT 0,
        source_type TEXT NOT NULL DEFAULT '',
        updated_at TEXT NOT NULL DEFAULT '2026-07-18T00:00:00.000Z',
        deleted_at TEXT
      );
      CREATE TABLE attachment_local_state (
        attachment_id TEXT PRIMARY KEY NOT NULL,
        session_id TEXT NOT NULL,
        relative_path TEXT NOT NULL,
        availability TEXT NOT NULL DEFAULT 'present',
        absent_sha256 TEXT NOT NULL DEFAULT '',
        pending_unlink INTEGER NOT NULL DEFAULT 0,
        updated_at TEXT NOT NULL DEFAULT '2026-07-18T00:00:00.000Z'
      );
      CREATE TABLE attachment_transfer_jobs (
        id TEXT PRIMARY KEY NOT NULL,
        attachment_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        workspace_id TEXT NOT NULL,
        direction TEXT NOT NULL,
        expected_sha256 TEXT NOT NULL,
        expected_size_bytes INTEGER NOT NULL DEFAULT 0,
        object_key TEXT NOT NULL DEFAULT '',
        phase TEXT NOT NULL DEFAULT 'queued',
        attempt_count INTEGER NOT NULL DEFAULT 0,
        last_error TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL DEFAULT '2026-07-18T00:00:00.000Z',
        updated_at TEXT NOT NULL DEFAULT '2026-07-18T00:00:00.000Z',
        completed_at TEXT
      );
      CREATE UNIQUE INDEX idx_attachment_transfer_jobs_live_version
        ON attachment_transfer_jobs (attachment_id, expected_sha256, expected_size_bytes)
        WHERE direction IN ('upload', 'download') AND phase <> 'completed';
    `);

    const shaOld = "a".repeat(64);
    const shaNew = "b".repeat(64);
    const shaFresh = "c".repeat(64);
    db.prepare(
      `INSERT INTO session_attachments (
        id, workspace_id, session_id, sha256, size_bytes,
        cloud_object_key, cloud_sync_enabled, source_type
      ) VALUES
        ('session-audio:evicted-on', 'workspace-1', 's1', ?, 512, 'owner/old-on.anb1', 1, 'session_audio'),
        ('session-audio:evicted-off', 'workspace-1', 's2', ?, 512, 'owner/old-off.anb1', 0, 'session_audio'),
        ('session-audio:pending-unlink', 'workspace-1', 's3', ?, 512, 'owner/pending.anb1', 1, 'session_audio'),
        ('session-audio:replaced', 'workspace-1', 's4', ?, 512, 'owner/new-mobile-recording.anb1', 1, 'session_audio'),
        ('session-audio:fresh-remote', 'workspace-1', 's5', ?, 512, 'owner/fresh.anb1', 1, 'session_audio')`,
    ).run(shaOld, shaOld, shaOld, shaNew, shaFresh);
    db.prepare(
      `INSERT INTO attachment_local_state (
        attachment_id, session_id, relative_path, availability, absent_sha256, pending_unlink
      ) VALUES
        ('session-audio:evicted-on', 's1', 'audio.mp3', 'absent', ?, 0),
        ('session-audio:evicted-off', 's2', 'audio.mp3', 'absent', ?, 0),
        ('session-audio:pending-unlink', 's3', 'audio.mp3', 'absent', ?, 1),
        ('session-audio:replaced', 's4', 'audio.mp3', 'absent', ?, 0)`,
    ).run(shaOld, shaOld, shaOld, shaOld);

    let nextJob = 0;
    const { id: idMock } = await import("~/shared/utils");
    vi.mocked(idMock).mockImplementation(() => `sqlite-job-${++nextJob}`);

    mocks.execute.mockImplementation(
      async (sql: string, params: unknown[] = []) =>
        db.prepare(sql).all(...(params as SQLInputValue[])),
    );
    mocks.executeTransaction.mockImplementation(
      async (statements: Array<{ sql: string; params: unknown[] }>) => {
        db.exec("BEGIN IMMEDIATE");
        try {
          const counts = statements.map((stmt) =>
            Number(
              db.prepare(stmt.sql).run(...(stmt.params as SQLInputValue[]))
                .changes,
            ),
          );
          db.exec("COMMIT");
          return counts;
        } catch (error) {
          db.exec("ROLLBACK");
          throw error;
        }
      },
    );

    try {
      await expect(reconcileAttachmentTransferJobs()).resolves.toBe(2);

      const jobs = db
        .prepare(
          `SELECT attachment_id, direction, expected_sha256, object_key
           FROM attachment_transfer_jobs
           ORDER BY attachment_id`,
        )
        .all();
      expect(jobs).toEqual([
        {
          attachment_id: "session-audio:fresh-remote",
          direction: "download",
          expected_sha256: shaFresh,
          object_key: "owner/fresh.anb1",
        },
        {
          attachment_id: "session-audio:replaced",
          direction: "download",
          expected_sha256: shaNew,
          object_key: "owner/new-mobile-recording.anb1",
        },
      ]);
    } finally {
      vi.mocked(idMock).mockImplementation(() => "new-job-id");
      db.close();
    }
  });

  it("invalidates active process-local attempts immediately after startup", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([3]);

    await expect(resetProcessLocalAttachmentTransferAttempts()).resolves.toBe(
      3,
    );

    const [statement] = mocks.executeTransaction.mock.calls[0]![0];
    expect(statement.sql).toContain("attempt_count = attempt_count + 1");
    expect(statement.sql).toContain(
      "cache_id = CASE WHEN direction = 'delete' THEN cache_id ELSE '' END",
    );
    expect(statement.sql).toContain("WHERE phase IN");
    expect(statement.sql).not.toContain("updated_at <");
  });

  it("keeps recurring stale recovery fenced and time-bounded", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([1]);

    await recoverInterruptedAttachmentTransfers(
      [{ id: "active-job", attemptCount: 9 }],
      "2026-07-18T00:00:00.000Z",
    );

    const [statement] = mocks.executeTransaction.mock.calls[0]![0];
    expect(statement.sql).toContain("attempt_count = attempt_count + 1");
    expect(statement.sql).toContain("updated_at < ?");
    expect(statement.sql).toContain("AND NOT ((id = ? AND attempt_count = ?))");
    expect(statement.params.slice(-3)).toEqual([
      "2026-07-18T00:00:00.000Z",
      "active-job",
      9,
    ]);
  });

  it("preflights current and replaced-object delete intent", async () => {
    const currentDeleteJob = deleteJob({ cloudSyncEnabled: false });
    const oldDeleteJob = deleteJob({ objectKey: "owner/old-version.anb1" });
    mocks.executeTransaction
      .mockResolvedValueOnce([1, 0])
      .mockResolvedValueOnce([1, 0]);

    await expect(
      prepareAttachmentTransferDelete(currentDeleteJob),
    ).resolves.toBe(true);
    await expect(prepareAttachmentTransferDelete(oldDeleteJob)).resolves.toBe(
      true,
    );

    const [prepared, superseded] = mocks.executeTransaction.mock.calls[0]![0];
    expect(prepared.sql).toContain("attachment.cloud_sync_enabled = 0");
    expect(prepared.sql).toContain("local.availability, 'absent') = 'present'");
    expect(prepared.sql).toContain("attempt_count = ?");
    expect(superseded.sql).toContain("AND NOT");

    const [oldPrepared] = mocks.executeTransaction.mock.calls[1]![0];
    expect(oldPrepared.sql).toContain("attachment.sha256 <> ?");
    expect(oldPrepared.sql).toContain("attachment.size_bytes <> ?");
    expect(oldPrepared.sql).toContain("attachment.cloud_object_key <> ?");
    expect(oldPrepared.params.slice(-10)).toEqual([
      job.attachmentId,
      job.sessionId,
      job.workspaceId,
      job.attachmentId,
      job.sessionId,
      job.workspaceId,
      oldDeleteJob.objectKey,
      oldDeleteJob.objectKey,
      job.expectedSha256,
      job.expectedSizeBytes,
    ]);
  });

  it("does not preflight a delete whose intent changed", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([0, 1]);

    await expect(prepareAttachmentTransferDelete(deleteJob())).resolves.toBe(
      false,
    );

    const [, superseded] = mocks.executeTransaction.mock.calls[0]![0];
    expect(superseded.sql).toContain("phase = 'finalizing'");
    expect(superseded.sql).not.toContain("phase = 'completed'");
  });

  it("completes a cancelled delete only while the exact intent stays superseded", async () => {
    const currentDeleteJob = deleteJob();
    mocks.executeTransaction.mockResolvedValueOnce([1]);

    await expect(
      completeCancelledAttachmentTransferDelete(currentDeleteJob),
    ).resolves.toBeUndefined();

    const [complete] = mocks.executeTransaction.mock.calls[0]![0];
    expect(complete.sql).toContain("phase = 'completed'");
    expect(complete.sql).toContain("phase = 'finalizing'");
    expect(complete.sql).toContain("AND NOT");
    expect(complete.sql).toContain("attachment_id = ?");
    expect(complete.params.slice(2, 12)).toEqual([
      currentDeleteJob.id,
      currentDeleteJob.attemptCount,
      currentDeleteJob.attachmentId,
      currentDeleteJob.sessionId,
      currentDeleteJob.workspaceId,
      currentDeleteJob.expectedSha256,
      currentDeleteJob.expectedSizeBytes,
      currentDeleteJob.objectKey,
      currentDeleteJob.attachmentId,
      currentDeleteJob.sessionId,
    ]);
  });

  it("uses a fresh request id when delete intent returns after cancellation", async () => {
    const currentDeleteJob = deleteJob();
    mocks.executeTransaction.mockResolvedValueOnce([0, 1, 1]);

    await expect(
      completeCancelledAttachmentTransferDelete(currentDeleteJob),
    ).resolves.toBeUndefined();

    const [, restart, replacement] = mocks.executeTransaction.mock.calls[0]![0];
    expect(restart.sql).toContain("phase = 'completed'");
    expect(restart.sql).toContain("AND (");
    expect(replacement.sql).toContain("INSERT INTO attachment_transfer_jobs");
    expect(replacement.sql).toContain("job.completed_at = ?");
    expect(replacement.params[0]).toBe("new-job-id");
    expect(replacement.params.slice(4, 10)).toEqual([
      currentDeleteJob.attachmentId,
      currentDeleteJob.sessionId,
      currentDeleteJob.workspaceId,
      currentDeleteJob.expectedSha256,
      currentDeleteJob.expectedSizeBytes,
      currentDeleteJob.objectKey,
    ]);
  });

  it("atomically queues an exact preservation download before retiring a delete", async () => {
    const currentDeleteJob = deleteJob({ cloudSyncEnabled: false });
    mocks.executeTransaction.mockResolvedValueOnce([1, 1, 1]);

    await expect(
      deferAttachmentTransferDeleteForPreservation(currentDeleteJob),
    ).resolves.toBeUndefined();

    const [queue, markAbsent, complete] =
      mocks.executeTransaction.mock.calls[0]![0];
    expect(queue.sql).toContain("'download'");
    expect(queue.sql).toContain("attachment.sha256 = job.expected_sha256");
    expect(queue.sql).toContain("attachment.cloud_object_key = job.object_key");
    expect(queue.params).toEqual([
      "new-job-id",
      currentDeleteJob.id,
      currentDeleteJob.attemptCount,
      currentDeleteJob.attachmentId,
      currentDeleteJob.sessionId,
      currentDeleteJob.workspaceId,
      currentDeleteJob.expectedSha256,
      currentDeleteJob.expectedSizeBytes,
      currentDeleteJob.objectKey,
    ]);
    expect(markAbsent.sql).toContain("availability = excluded.availability");
    expect(markAbsent.sql).toContain("preservation.direction = 'download'");
    expect(markAbsent.expectedRowsAffected).toBe(1);
    expect(complete.sql).toContain("local.availability = 'absent'");
    expect(complete.sql).toContain("preservation.phase <> 'completed'");
    expect(complete.expectedRowsAffected).toBe(1);
  });

  it("does not retire a delete without an exact live preservation download", async () => {
    mocks.executeTransaction.mockRejectedValueOnce(
      new Error("Unexpected rows affected for statement 1"),
    );

    await expect(
      deferAttachmentTransferDeleteForPreservation(deleteJob()),
    ).rejects.toThrow("Unexpected rows affected");
  });

  it("fences both attachment and job completion from a stale attempt", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([0, 0, 0]);

    await expect(completeUpload(job, "owner/object.anb1")).rejects.toThrow(
      "Attachment transfer is no longer active",
    );

    const statements = mocks.executeTransaction.mock.calls[0]![0];
    expect(statements).toHaveLength(3);
    expect(statements[0].sql).toContain("job.attempt_count = ?");
    expect(statements[0].sql).toContain("job.direction = 'upload'");
    expect(statements[0].params.slice(-2)).toEqual([job.id, job.attemptCount]);
    expect(statements[2].sql).toContain("attempt_count = ?");
    expect(statements[2].params.slice(-2)).toEqual([job.id, job.attemptCount]);
  });

  it("records a promoted object so changed intent can reconcile its cleanup", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([1, 0, 1]);

    await expect(completeUpload(job, "owner/object.anb1")).resolves.toBe(true);

    const [adopt] = mocks.executeTransaction.mock.calls[0]![0];
    expect(adopt.sql).not.toContain("cloud_sync_enabled = 1");
    expect(adopt.sql).not.toContain("deleted_at IS NULL");
  });

  it("does not attach a promoted object to a different attachment version", async () => {
    mocks.executeTransaction.mockResolvedValueOnce([0, 1, 1]);

    await expect(completeUpload(job, "owner/object.anb1")).resolves.toBe(false);

    const [, cleanup] = mocks.executeTransaction.mock.calls[0]![0];
    expect(cleanup.sql).toContain("'delete'");
    expect(cleanup.sql).toContain("attachment.sha256 = job.expected_sha256");
    expect(cleanup.params).toEqual([
      "new-job-id",
      "owner/object.anb1",
      job.id,
      job.attemptCount,
      "owner/object.anb1",
    ]);
  });

  it("fences phase, retry, and terminal failure writes from a stale attempt", async () => {
    mocks.executeTransaction.mockResolvedValue([0]);

    await expect(markPhase(job, "finalizing")).rejects.toThrow(
      "Attachment transfer is no longer active",
    );
    await retryAttachmentTransferJob(job, "retry", new Date(0));
    await failAttachmentTransferJob(job, "failed");

    for (const [statements] of mocks.executeTransaction.mock.calls) {
      const [statement] = statements;
      expect(statement.sql).toContain("attempt_count = ?");
      expect(statement.params.slice(-2)).toEqual([job.id, job.attemptCount]);
    }
  });

  it("does not hand an interleaved newer claim to the stale claimant", async () => {
    mocks.execute
      .mockResolvedValueOnce([{ id: job.id, attempt_count: 3 }])
      .mockResolvedValueOnce([]);
    mocks.executeTransaction.mockResolvedValueOnce([1]);

    await expect(claimNextAttachmentTransferJob()).resolves.toBeUndefined();

    const [claim] = mocks.executeTransaction.mock.calls[0]![0];
    expect(claim.sql).toContain("attempt_count = ?");
    expect(claim.params[3]).toBe(3);
    expect(mocks.execute.mock.calls[1]![1]).toEqual([job.id, 4]);
  });
});
