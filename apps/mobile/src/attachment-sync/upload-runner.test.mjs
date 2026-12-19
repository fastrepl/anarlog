import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";

const db = new DatabaseSync(":memory:");
globalThis.attachmentUploadTestDb = {
  execute(sql, params = []) {
    return db.prepare(sql).all(...params);
  },
  executeTransaction(statements) {
    db.exec("BEGIN IMMEDIATE");
    try {
      const results = statements.map(
        ({ sql, params = [], expectedRowsAffected }) => {
          const changed = Number(db.prepare(sql).run(...params).changes);
          if (
            expectedRowsAffected !== undefined &&
            changed !== expectedRowsAffected
          ) {
            throw new Error(
              `expected ${expectedRowsAffected} affected rows, got ${changed}`,
            );
          }
          return changed;
        },
      );
      db.exec("COMMIT");
      return results;
    } catch (error) {
      db.exec("ROLLBACK");
      throw error;
    }
  },
};

for (const name of [
  "20260710223922_canonical_data_model.sql",
  "20260717140000_attachment_local_state.sql",
  "20260717150000_attachment_transfer_jobs.sql",
  "20260717170000_attachment_cloud_sync_intent.sql",
]) {
  db.exec(
    readFileSync(
      new URL(`../../../../crates/db-app/migrations/${name}`, import.meta.url),
      "utf8",
    ),
  );
}

const root = new URL("../", import.meta.url);
let idSeq = 0;
globalThis.attachmentUploadTestRuntime = null;
const mocks = {
  "@/db": `export const execute = async (sql, params) => globalThis.attachmentUploadTestDb.execute(sql, params);
    export const executeTransaction = async (statements) => globalThis.attachmentUploadTestDb.executeTransaction(statements);`,
  "@/db/client": `export async function describeAttachmentUpload(...args) {
      if (globalThis.attachmentUploadTestRuntime?.bridge) {
        return await globalThis.attachmentUploadTestRuntime.bridge.describeUpload(...args);
      }
      throw new Error("unexpected default describe");
    }
    export async function prepareAttachmentUpload(...args) {
      if (globalThis.attachmentUploadTestRuntime?.bridge) {
        return await globalThis.attachmentUploadTestRuntime.bridge.prepareUpload(...args);
      }
      throw new Error("unexpected default prepare");
    }
    export async function readAttachmentUploadRange(...args) {
      if (globalThis.attachmentUploadTestRuntime?.bridge) {
        return await globalThis.attachmentUploadTestRuntime.bridge.readUploadRange(...args);
      }
      throw new Error("unexpected default read");
    }
    export async function cleanupAttachmentUploadCache(...args) {
      if (globalThis.attachmentUploadTestRuntime?.bridge) {
        return await globalThis.attachmentUploadTestRuntime.bridge.cleanupCache(...args);
      }
      return true;
    }`,
  "@/audio/audio-file-readers": `export function retainSessionAudioReader() { return () => {}; }`,
  "@/data/session-audio-retirement": `export async function retireAllSupersededSessionAudio() { return 0; }
    export async function retireSupersededSessionAudio() { return 0; }`,
  "@/lib/env": `export const env = { apiUrl: "https://api.anarlog.test", supabaseUrl: "https://supabase.anarlog.test" };`,
  "@/lib/error-reporting": `export function captureOperationalError() {}`,
  "@/lib/ids": `let seq = 0;
    export const id = () => \`00000000-0000-4000-8000-\${String(++seq).padStart(12, "0")}\`;
    export const nowIso = () => new Date().toISOString();`,
  "@anlg/supabase/storage": `export function uploadPrivateAttachment(...args) {
      if (globalThis.attachmentUploadTestRuntime?.uploader) {
        return globalThis.attachmentUploadTestRuntime.uploader(...args);
      }
      return { promise: Promise.resolve(), abort: async () => {} };
    }`,
  "@anlg/supabase/attachment-backups": `export class AttachmentBackupGatewayError extends Error {
      constructor(status, code) {
        super(\`Attachment backup request failed (\${status}: \${code})\`);
        this.status = status;
        this.code = code;
      }
    }
    export function createAttachmentBackupClient(...args) {
      if (globalThis.attachmentUploadTestRuntime?.createClient) {
        return globalThis.attachmentUploadTestRuntime.createClient(...args);
      }
      throw new Error("unexpected default client");
    }
    export function isAttachmentBackupDependencyAppeared(error) {
      return error instanceof AttachmentBackupGatewayError && error.status === 409 && error.code === "attachment_backup_dependency_appeared";
    }
    export function isAttachmentBackupDeleteCancelled(error) {
      return error instanceof AttachmentBackupGatewayError && error.status === 409 && error.code === "attachment_backup_delete_cancelled";
    }`,
};

const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier]) {
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    }
    if (specifier.startsWith("@/")) {
      const url = new URL(`${specifier.slice(2)}.ts`, root);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      context.parentURL
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const { AttachmentBackupGatewayError } =
  await import("@anlg/supabase/attachment-backups");
const {
  MOBILE_ATTACHMENT_UPLOAD_PAUSED,
  completeMobileAttachmentUpload,
  mobileAttachmentDeleteRefsKey,
  mobileAttachmentUploadStore,
  reconcileMobileAttachmentUploads,
} = await import("./upload-store.ts");
const {
  activateMobileAttachmentUploads,
  requestMobileAttachmentUploads,
  runMobileAttachmentDeletePass,
  runMobileAttachmentUploadPass,
} = await import("./upload-runner.ts");

test.after(() => {
  hooks.deregister();
  db.close();
  delete globalThis.attachmentUploadTestDb;
  delete globalThis.attachmentUploadTestRuntime;
});

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.fail("condition was not reached");
}

const OWNER_ID = "550e8400-e29b-41d4-a716-446655440000";
const SHA256_A = "a".repeat(64);
const CIPHERTEXT_SHA256 = "b".repeat(64);
const ATTACHMENT_REF = "A".repeat(43);
const VERSION_REF = "B".repeat(43);

function resetDatabase() {
  db.exec(`
    DELETE FROM attachment_transfer_jobs;
    DELETE FROM attachment_local_state;
    DELETE FROM session_attachments;
    DELETE FROM sessions;
    DELETE FROM app_settings;
  `);
}

function seedAttachment({
  sessionId,
  attachmentId = `session-audio:${sessionId}`,
  sha256 = SHA256_A,
  sizeBytes = 4096,
  cloudSyncEnabled = 1,
}) {
  const now = "2026-12-01T00:00:00.000Z";
  db.prepare(
    "INSERT INTO sessions (id, workspace_id, created_at, updated_at) VALUES (?, 'ws-1', ?, ?)",
  ).run(sessionId, now, now);
  db.prepare(
    `INSERT INTO session_attachments (
      id, workspace_id, session_id, filename, relative_path, content_type,
      size_bytes, sha256, storage_kind, cloud_object_key, source_type,
      source_id, metadata_json, cloud_sync_enabled, created_at, updated_at, deleted_at
    ) VALUES (?, 'ws-1', ?, 'audio.wav', 'audio.wav', 'audio/wav', ?, ?, 'local_file', '', 'session_audio', 'primary', '{}', ?, ?, ?, NULL)`,
  ).run(attachmentId, sessionId, sizeBytes, sha256, cloudSyncEnabled, now, now);
  db.prepare(
    `INSERT INTO attachment_local_state (
      attachment_id, session_id, relative_path, availability, updated_at
    ) VALUES (?, ?, 'audio.wav', 'present', ?)`,
  ).run(attachmentId, sessionId, now);
  return { sessionId, attachmentId };
}

function createFakePipeline({ objectId, onPromote, onScheduleDelete }) {
  const objectKey = `${OWNER_ID}/${objectId}.anb1`;
  const deletedRequests = [];
  const client = {
    async reserve() {
      return {
        objectId,
        objectKey,
        objectState: "reserved",
        ciphertextSizeBytes: 4160,
        formatVersion: 1,
        ciphertextSha256: null,
      };
    },
    async grantUpload() {
      return {
        objectId,
        objectKey,
        objectState: "reserved",
        ciphertextSizeBytes: 4160,
        ciphertextSha256: CIPHERTEXT_SHA256,
        formatVersion: 1,
        uploadExpiresAt: null,
        uploadToken: "signed-token",
      };
    },
    async finalize() {
      return { objectKey, objectState: "ready", wasFinalized: true };
    },
    async head() {
      return null;
    },
    async promote() {
      onPromote?.(objectKey);
      return {
        currentObjectKey: objectKey,
        currentVersionRef: VERSION_REF,
        currentCiphertextSha256: CIPHERTEXT_SHA256,
        displacedObjectKey: null,
        wasPromoted: true,
      };
    },
    async scheduleDelete(request) {
      deletedRequests.push(request);
      if (onScheduleDelete) {
        return await onScheduleDelete(request);
      }
      return {
        ...request,
        deleteFenceId: "fence-1",
        deleteGeneration: 1,
        deleteNotBefore: "2026-12-01T00:05:00.000Z",
      };
    },
  };
  const bridge = {
    async describeUpload() {
      return {
        attachmentRef: ATTACHMENT_REF,
        versionRef: VERSION_REF,
        ciphertextSizeBytes: 4160,
        formatVersion: 1,
      };
    },
    async prepareUpload() {
      return {
        cacheId: `11111111-1111-4111-8111-${String(++idSeq).padStart(12, "0")}`,
        ciphertextSha256: CIPHERTEXT_SHA256,
        ciphertextSizeBytes: 4160,
      };
    },
    async readUploadRange() {
      return new Uint8Array(0);
    },
    async cleanupCache() {
      return true;
    },
  };
  return {
    objectKey,
    deletedRequests,
    dependencies: {
      client,
      store: mobileAttachmentUploadStore,
      uploader: () => ({ promise: Promise.resolve(), abort: async () => {} }),
      supabaseUrl: "https://supabase.anarlog.test",
      bridge,
    },
  };
}

test("in-flight upload completing after cloud-sync opt-out enqueues and schedules remote delete instead of orphaning cloud_object_key", async () => {
  resetDatabase();
  const { attachmentId } = seedAttachment({ sessionId: "session-opt-out" });
  const objectId = "9cfb2f08-a02f-41cf-a13e-07f36b87ef2b";
  const { objectKey, deletedRequests, dependencies } = createFakePipeline({
    objectId,
    onPromote() {
      db.prepare(
        "UPDATE session_attachments SET cloud_sync_enabled = 0 WHERE id = ?",
      ).run(attachmentId);
    },
  });

  await runMobileAttachmentUploadPass(dependencies);

  const attachment = db
    .prepare(
      "SELECT storage_kind, cloud_object_key, cloud_sync_enabled FROM session_attachments WHERE id = ?",
    )
    .get(attachmentId);
  assert.equal(attachment.storage_kind, "local_file");
  assert.equal(attachment.cloud_object_key, "");
  assert.equal(attachment.cloud_sync_enabled, 0);

  const jobs = db
    .prepare(
      "SELECT direction, phase, object_key FROM attachment_transfer_jobs WHERE attachment_id = ? ORDER BY direction",
    )
    .all(attachmentId)
    .map((row) => ({ ...row }));
  assert.deepEqual(jobs, [
    { direction: "delete", phase: "completed", object_key: objectKey },
    { direction: "upload", phase: "completed", object_key: objectKey },
  ]);

  assert.equal(deletedRequests.length, 1);
  assert.equal(deletedRequests[0].objectKey, objectKey);
  assert.equal(deletedRequests[0].attachmentRef, ATTACHMENT_REF);
  assert.equal(deletedRequests[0].versionRef, VERSION_REF);
  assert.equal(
    db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(mobileAttachmentDeleteRefsKey(objectKey)),
    undefined,
  );
});

test("in-flight upload completing after tombstone durably enqueues delete and retries after transient failure", async () => {
  resetDatabase();
  const { attachmentId } = seedAttachment({ sessionId: "session-tombstoned" });
  const objectId = "7911712f-122e-4ff3-9517-c3f099bdeee6";
  let failDeleteOnce = true;
  const { objectKey, deletedRequests, dependencies } = createFakePipeline({
    objectId,
    onPromote() {
      db.prepare(
        "UPDATE session_attachments SET deleted_at = '2026-12-01T00:00:01.000Z' WHERE id = ?",
      ).run(attachmentId);
    },
    async onScheduleDelete(request) {
      if (failDeleteOnce) {
        failDeleteOnce = false;
        throw new AttachmentBackupGatewayError(503, "service_unavailable");
      }
      return {
        ...request,
        deleteFenceId: "fence-2",
        deleteGeneration: 1,
        deleteNotBefore: "2026-12-01T00:05:00.000Z",
      };
    },
  });

  await runMobileAttachmentUploadPass(dependencies);

  const attachment = db
    .prepare(
      "SELECT cloud_object_key, deleted_at FROM session_attachments WHERE id = ?",
    )
    .get(attachmentId);
  assert.equal(attachment.cloud_object_key, "");
  assert.notEqual(attachment.deleted_at, null);

  const pendingDelete = db
    .prepare(
      "SELECT id, phase, object_key FROM attachment_transfer_jobs WHERE direction = 'delete' AND attachment_id = ?",
    )
    .get(attachmentId);
  assert.equal(pendingDelete.phase, "retry_wait");
  assert.equal(pendingDelete.object_key, objectKey);
  assert.notEqual(
    db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(mobileAttachmentDeleteRefsKey(objectKey)),
    undefined,
  );

  db.prepare(
    "UPDATE attachment_transfer_jobs SET next_attempt_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
  ).run(pendingDelete.id);
  await runMobileAttachmentUploadPass(dependencies);

  assert.equal(deletedRequests.length, 2);
  assert.equal(deletedRequests[0].deleteRequestId, pendingDelete.id);
  assert.equal(deletedRequests[1].deleteRequestId, pendingDelete.id);
  const completedDelete = db
    .prepare("SELECT phase FROM attachment_transfer_jobs WHERE id = ?")
    .get(pendingDelete.id);
  assert.equal(completedDelete.phase, "completed");
  assert.equal(
    db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(mobileAttachmentDeleteRefsKey(objectKey)),
    undefined,
  );
});

test("completeMobileAttachmentUpload distinguishes committed from orphaned_by_opt_out_or_delete", async () => {
  resetDatabase();
  const { attachmentId } = seedAttachment({ sessionId: "session-committed" });
  await mobileAttachmentUploadStore.reconcile();
  const job = await mobileAttachmentUploadStore.claimNext();
  assert.ok(job);

  const objectKey = `${OWNER_ID}/22222222-2222-4222-8222-222222222222.anb1`;
  const result = await completeMobileAttachmentUpload(job, objectKey, {
    attachmentRef: ATTACHMENT_REF,
    versionRef: VERSION_REF,
  });
  assert.deepEqual(result, { outcome: "committed", objectKey });
  assert.equal(
    db
      .prepare(
        "SELECT COUNT(*) AS count FROM attachment_transfer_jobs WHERE direction = 'delete'",
      )
      .get().count,
    0,
  );

  const optedOut = seedAttachment({ sessionId: "session-opted-out-direct" });
  await mobileAttachmentUploadStore.reconcile();
  const job2 = await mobileAttachmentUploadStore.claimNext();
  assert.ok(job2);
  db.prepare(
    "UPDATE session_attachments SET cloud_sync_enabled = 0 WHERE id = ?",
  ).run(optedOut.attachmentId);

  const orphanKey = `${OWNER_ID}/33333333-3333-4333-8333-333333333333.anb1`;
  const orphanResult = await completeMobileAttachmentUpload(job2, orphanKey, {
    attachmentRef: ATTACHMENT_REF,
    versionRef: VERSION_REF,
  });
  assert.equal(orphanResult.outcome, "orphaned_by_opt_out_or_delete");
  assert.equal(orphanResult.reason, "opted_out");
  assert.equal(orphanResult.objectKey, orphanKey);
  assert.equal(orphanResult.deleteEnqueued, true);
  assert.ok(orphanResult.deleteJobId);
  assert.equal(
    db
      .prepare(
        "SELECT phase FROM attachment_transfer_jobs WHERE id = ? AND direction = 'delete'",
      )
      .get(orphanResult.deleteJobId).phase,
    "queued",
  );
  assert.equal(
    db
      .prepare("SELECT cloud_object_key FROM session_attachments WHERE id = ?")
      .get(attachmentId).cloud_object_key,
    objectKey,
  );
});

test("tombstoning during a ready reservation avoids current-only deletion retries and handles null scheduleDelete 404 results terminally", async () => {
  resetDatabase();
  const { sessionId, attachmentId } = seedAttachment({
    sessionId: "session-ready-tombstone",
  });
  const objectId = "44444444-4444-4444-8444-444444444444";
  const objectKey = `${OWNER_ID}/${objectId}.anb1`;
  const serverObjectStates = new Map([[objectKey, "ready"]]);
  let promoteCalls = 0;
  const deletedRequests = [];
  const { dependencies } = createFakePipeline({
    objectId,
    onPromote(key) {
      promoteCalls += 1;
      serverObjectStates.set(key, "current");
    },
    onScheduleDelete(request) {
      deletedRequests.push(request);
      if (serverObjectStates.get(request.objectKey) !== "current") {
        return null;
      }
      return {
        ...request,
        deleteFenceId: "fence-3",
        deleteGeneration: 1,
        deleteNotBefore: "2026-12-01T00:05:00.000Z",
      };
    },
  });
  dependencies.client.reserve = async () => {
    db.prepare(
      "UPDATE session_attachments SET deleted_at = '2026-12-01T00:00:01.000Z' WHERE id = ?",
    ).run(attachmentId);
    return {
      objectId,
      objectKey,
      objectState: "ready",
      ciphertextSizeBytes: 4160,
      formatVersion: 1,
      ciphertextSha256: CIPHERTEXT_SHA256,
    };
  };

  await runMobileAttachmentUploadPass(dependencies);

  assert.equal(promoteCalls, 0);
  assert.equal(deletedRequests.length, 0);
  assert.equal(
    db
      .prepare("SELECT cloud_object_key FROM session_attachments WHERE id = ?")
      .get(attachmentId).cloud_object_key,
    "",
  );
  const jobs = db
    .prepare(
      "SELECT direction, phase, object_key FROM attachment_transfer_jobs WHERE attachment_id = ? ORDER BY direction",
    )
    .all(attachmentId)
    .map((row) => ({ ...row }));
  assert.deepEqual(jobs, [
    { direction: "upload", phase: "completed", object_key: objectKey },
  ]);

  const now = "2026-12-01T00:00:02.000Z";
  db.prepare(
    `INSERT INTO attachment_transfer_jobs (
      id, attachment_id, session_id, workspace_id, direction,
      expected_sha256, expected_size_bytes, object_key, phase, next_attempt_at
    ) VALUES (?, ?, ?, 'ws-1', 'delete', ?, 4096, ?, 'queued', '2026-01-01T00:00:00.000Z')`,
  ).run("delete-ready-orphan", attachmentId, sessionId, SHA256_A, objectKey);
  db.prepare(
    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, ?, ?)",
  ).run(
    mobileAttachmentDeleteRefsKey(objectKey),
    JSON.stringify({
      attachmentRef: ATTACHMENT_REF,
      versionRef: VERSION_REF,
    }),
    now,
  );

  await runMobileAttachmentDeletePass(dependencies);

  assert.equal(deletedRequests.length, 1);
  const deleteRow = db
    .prepare(
      "SELECT phase, last_error FROM attachment_transfer_jobs WHERE id = ?",
    )
    .get("delete-ready-orphan");
  assert.equal(deleteRow.phase, "completed");
  assert.equal(deleteRow.last_error, "");
  assert.equal(
    db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(mobileAttachmentDeleteRefsKey(objectKey)),
    undefined,
  );

  await runMobileAttachmentDeletePass(dependencies);
  assert.equal(deletedRequests.length, 1);
});

test("deactivating the upload runner cancels an in-flight upload without finalizing or promoting it", async () => {
  resetDatabase();
  const { attachmentId } = seedAttachment({ sessionId: "session-switch-off" });
  const objectId = "66666666-6666-4666-8666-666666666666";
  let reserveCalls = 0;
  let finalizeCalls = 0;
  let promoteCalls = 0;
  let cleanupCacheCalls = 0;
  let uploadStarted = false;
  let uploadAborted = false;

  const { dependencies } = createFakePipeline({
    objectId,
    onPromote() {
      promoteCalls += 1;
    },
  });
  const baseReserve = dependencies.client.reserve;
  dependencies.client.reserve = async (...args) => {
    reserveCalls += 1;
    return await baseReserve(...args);
  };
  const baseFinalize = dependencies.client.finalize;
  dependencies.client.finalize = async (...args) => {
    finalizeCalls += 1;
    return await baseFinalize(...args);
  };
  dependencies.bridge.cleanupCache = async () => {
    cleanupCacheCalls += 1;
    return true;
  };

  globalThis.attachmentUploadTestRuntime = {
    createClient: () => dependencies.client,
    bridge: dependencies.bridge,
    uploader() {
      uploadStarted = true;
      let rejectUpload;
      const promise = new Promise((_resolve, reject) => {
        rejectUpload = reject;
      });
      return {
        promise,
        async abort() {
          uploadAborted = true;
          const error = new Error("private attachment upload aborted");
          error.name = "AbortError";
          rejectUpload(error);
        },
      };
    },
  };

  const runner = activateMobileAttachmentUploads({
    getAccessToken: () => "access-token",
  });
  try {
    runner.resume();
    await waitFor(() => uploadStarted);

    const activeJob = db
      .prepare(
        "SELECT phase FROM attachment_transfer_jobs WHERE attachment_id = ? AND direction = 'upload'",
      )
      .get(attachmentId);
    assert.equal(activeJob.phase, "transferring");

    runner.stop();

    await waitFor(() => {
      const row = db
        .prepare(
          "SELECT phase FROM attachment_transfer_jobs WHERE attachment_id = ? AND direction = 'upload'",
        )
        .get(attachmentId);
      return row?.phase === "retry_wait";
    });

    assert.equal(uploadAborted, true);
    assert.equal(finalizeCalls, 0);
    assert.equal(promoteCalls, 0);
    assert.equal(cleanupCacheCalls, 1);

    const pausedJob = db
      .prepare(
        "SELECT phase, last_error FROM attachment_transfer_jobs WHERE attachment_id = ? AND direction = 'upload'",
      )
      .get(attachmentId);
    assert.equal(pausedJob.phase, "retry_wait");
    assert.equal(pausedJob.last_error, MOBILE_ATTACHMENT_UPLOAD_PAUSED);
    assert.equal(
      db
        .prepare(
          "SELECT COUNT(*) AS count FROM attachment_transfer_jobs WHERE direction = 'delete'",
        )
        .get().count,
      0,
    );
    const attachment = db
      .prepare(
        "SELECT storage_kind, cloud_object_key FROM session_attachments WHERE id = ?",
      )
      .get(attachmentId);
    assert.equal(attachment.storage_kind, "local_file");
    assert.equal(attachment.cloud_object_key, "");

    requestMobileAttachmentUploads();
    runner.resume();
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(reserveCalls, 1);
  } finally {
    runner.stop();
    globalThis.attachmentUploadTestRuntime = null;
  }
});

test("an upload retry persisted by an older build for a note kept on this device ends without touching its file", async () => {
  resetDatabase();
  const personal = seedAttachment({ sessionId: "personal-note" });
  const device = seedAttachment({ sessionId: "device-note" });
  db.exec(`
    UPDATE sessions SET workspace_id = 'device-home' WHERE id = 'device-note';
    UPDATE session_attachments SET workspace_id = 'device-home' WHERE session_id = 'device-note';
    INSERT INTO app_settings (id, value_json) VALUES ('device_home_workspace_id', '"device-home"');
  `);
  const persistRetry = db.prepare(
    `INSERT INTO attachment_transfer_jobs (
      id, attachment_id, session_id, workspace_id, direction, expected_sha256,
      expected_size_bytes, phase, attempt_count, next_attempt_at, last_error
    ) VALUES (?, ?, ?, ?, 'upload', ?, 4096, 'retry_wait', 9, '2026-12-01T00:00:00.000Z', 'workspace key unavailable')`,
  );
  persistRetry.run(
    "old-personal",
    personal.attachmentId,
    "personal-note",
    "ws-1",
    SHA256_A,
  );
  persistRetry.run(
    "old-device",
    device.attachmentId,
    "device-note",
    "device-home",
    SHA256_A,
  );
  const described = [];
  const { objectKey, dependencies } = createFakePipeline({
    objectId: "4f0c2d7e-9a43-4f61-8f0e-6d2b1c9a7e10",
  });
  const describeUpload = dependencies.bridge.describeUpload;
  dependencies.bridge.describeUpload = async (jobId, ...rest) => {
    described.push(jobId);
    return await describeUpload(jobId, ...rest);
  };

  await runMobileAttachmentUploadPass(dependencies);
  await runMobileAttachmentUploadPass(dependencies);

  assert.deepEqual(described, ["old-personal"]);
  assert.deepEqual(
    db
      .prepare(
        "SELECT id, phase FROM attachment_transfer_jobs WHERE direction = 'upload' ORDER BY id",
      )
      .all()
      .map((row) => ({ ...row })),
    [
      { id: "old-device", phase: "completed" },
      { id: "old-personal", phase: "completed" },
    ],
  );
  assert.deepEqual(
    db
      .prepare(
        `SELECT attachment.session_id, attachment.cloud_object_key, local.availability
         FROM session_attachments AS attachment
         JOIN attachment_local_state AS local ON local.attachment_id = attachment.id
         ORDER BY attachment.session_id`,
      )
      .all()
      .map((row) => ({ ...row })),
    [
      {
        session_id: "device-note",
        cloud_object_key: "",
        availability: "present",
      },
      {
        session_id: "personal-note",
        cloud_object_key: objectKey,
        availability: "present",
      },
    ],
  );
});

test("reconcile never queues an upload for a note kept on this device", async () => {
  resetDatabase();
  seedAttachment({ sessionId: "personal-note" });
  seedAttachment({ sessionId: "device-note" });
  db.exec(`
    UPDATE sessions SET workspace_id = 'device-home' WHERE id = 'device-note';
    UPDATE session_attachments SET workspace_id = 'device-home' WHERE session_id = 'device-note';
    INSERT INTO app_settings (id, value_json) VALUES ('device_home_workspace_id', '"device-home"');
  `);

  assert.equal(await reconcileMobileAttachmentUploads(), 1);
  assert.deepEqual(
    db
      .prepare(
        "SELECT session_id FROM attachment_transfer_jobs WHERE direction = 'upload'",
      )
      .all()
      .map((row) => row.session_id),
    ["personal-note"],
  );
});
