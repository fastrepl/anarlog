import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { after, test } from "node:test";

const db = new DatabaseSync(":memory:");
globalThis.audioCatalogPersistence = db;
globalThis.recoveryFiles = new Map();
globalThis.recoveryTranscribed = [];
globalThis.failWriteMatcher = null;
globalThis.failHashMatcher = null;
globalThis.allowOperationalErrors = false;
globalThis.operationalErrors = [];
const mocks = {
  "@/db": `export function useLiveQuery() {} export async function execute(sql, params = []) { return globalThis.audioCatalogPersistence.prepare(sql).all(...params); } export async function executeTransaction(statements) {
    const db = globalThis.audioCatalogPersistence; db.exec('BEGIN');
    try { const result = statements.map(({sql, params = []}) => db.prepare(sql).run(...params).changes); db.exec('COMMIT'); return result; }
    catch (error) { db.exec('ROLLBACK'); throw error; }
  }`,
  "expo-file-system": `export const Paths = {document: '/fixture'}; export const FileMode = {ReadOnly: 'r', ReadWrite: 'rw'};
  export class Directory { constructor(...parts) { this.path = parts.map(p => typeof p === 'string' ? p : p.path).join('/'); } create() {} }
  export class File {
    constructor(...parts) {
      this.name = String(parts.at(-1));
      this.path = parts.map(p => typeof p === 'string' ? p : p.path).join('/');
    }
    get exists() { return globalThis.recoveryFiles.has(this.path); }
    get size() { return globalThis.recoveryFiles.get(this.path)?.length ?? 0; }
    create(options) {
      if (!options?.overwrite && this.exists) throw new Error('File exists: ' + this.path);
      globalThis.recoveryFiles.set(this.path, new Uint8Array(0));
    }
    delete() { globalThis.recoveryFiles.delete(this.path); }
    async copy(target) {
      const bytes = globalThis.recoveryFiles.get(this.path);
      if (!bytes) throw new Error('Missing file: ' + this.path);
      globalThis.recoveryFiles.set(target.path, bytes.slice());
    }
    async move(target, options) {
      const bytes = globalThis.recoveryFiles.get(this.path);
      if (!bytes) throw new Error('Missing file: ' + this.path);
      if (!options?.overwrite && globalThis.recoveryFiles.has(target.path)) throw new Error('Target exists');
      globalThis.recoveryFiles.set(target.path, bytes);
      globalThis.recoveryFiles.delete(this.path);
      this.path = target.path;
      this.name = target.name;
    }
    open() {
      const path = this.path;
      if (!globalThis.recoveryFiles.has(path)) throw new Error('Missing file: ' + path);
      return {
        path,
        offset: 0,
        readBytes(length) {
          const bytes = globalThis.recoveryFiles.get(path) ?? new Uint8Array(0);
          const slice = bytes.slice(this.offset, this.offset + length);
          this.offset += slice.length;
          return slice;
        },
        writeBytes(chunk) {
          if (globalThis.failWriteMatcher?.(path)) throw new Error('Simulated write failure: ' + path);
          const current = globalThis.recoveryFiles.get(path) ?? new Uint8Array(0);
          const next = new Uint8Array(Math.max(current.length, this.offset + chunk.length));
          next.set(current);
          next.set(chunk, this.offset);
          globalThis.recoveryFiles.set(path, next);
          this.offset += chunk.length;
        },
        close() {},
      };
    }
  }`,
  "./file-sha256": `export async function hashFileSha256(file) {
    const handle = file.open();
    if (globalThis.failHashMatcher?.(handle.path)) {
      handle.close();
      throw new Error('Simulated publication failure: ' + handle.path);
    }
    let size = 0;
    try {
      while (true) {
        const chunk = handle.readBytes(65536);
        if (!chunk.length) break;
        size += chunk.length;
      }
    } finally { handle.close(); }
    return {sha256: 'a'.repeat(64), sizeBytes: size || 44};
  }`,
  "@/attachment-sync/upload-runner": `export function requestMobileAttachmentUploads() {}`,
  "@/attachment-sync/upload-store": `export function requeueMobileAttachmentUpload() {}`,
  "@/lib/ids": `export {randomUUID as id} from 'node:crypto'; export const nowIso = () => new Date().toISOString();`,
  "@/data/transcribe": `export async function transcribeSession(id) { globalThis.recoveryTranscribed.push(id); }`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError(error) {
    if (globalThis.allowOperationalErrors) {
      globalThis.operationalErrors.push(error);
      return;
    }
    throw error;
  }`,
  "@/live-activity/meeting-recording-activity": `export async function clearStaleMeetingRecordingActivities() {}`,
};
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier === "./audio-catalog-model")
      return {
        url: new URL("./audio-catalog-model.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (specifier === "./summary-job")
      return {
        url: new URL("./summary-job.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (
      specifier === "./session-audio-retirement" ||
      specifier === "@/data/session-audio-retirement"
    )
      return {
        url: new URL("./session-audio-retirement.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (specifier === "@/data/audio-catalog")
      return {
        url: new URL("./audio-catalog.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (specifier === "@/audio/audio-file-readers")
      return {
        url: new URL("../audio/audio-file-readers.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (specifier === "@/audio/pcm-wav")
      return {
        url: new URL("../audio/pcm-wav.ts", import.meta.url).href,
        shortCircuit: true,
      };
    if (specifier === "@/audio/capture-lifecycle")
      return {
        url: new URL("../audio/capture-lifecycle.ts", import.meta.url).href,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});
const { recordSessionCaptureStart, catalogSessionAudio } =
  await import("./audio-catalog.ts");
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
after(() => {
  hooks.deregister();
  db.close();
  delete globalThis.audioCatalogPersistence;
});

function putFixtureWav(path, header, pcmBytes) {
  const bytes = new Uint8Array(header.length + pcmBytes.length);
  bytes.set(header, 0);
  bytes.set(pcmBytes, header.length);
  globalThis.recoveryFiles.set(path, bytes);
  return bytes;
}

test("recording recovery preserves the durable capture time while imports ignore stale recording metadata", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  db.exec("INSERT INTO sessions (id) VALUES ('recorded'), ('imported')");
  for (const sessionId of ["recorded", "imported"]) {
    await recordSessionCaptureStart(sessionId);
    putFixtureWav(
      `/fixture/sessions/${sessionId}/audio.wav`,
      wavHeader(0, 16000, 1),
      new Uint8Array(0),
    );
  }
  const capture = db
    .prepare(
      "SELECT json_extract(metadata_json, '$.mobile_capture_started_at_ms') AS time FROM sessions WHERE id = 'recorded'",
    )
    .get().time;
  assert.ok(Number.isFinite(capture));
  await catalogSessionAudio("recorded", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  await catalogSessionAudio("imported", {
    source: "import",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  const metadata = (sessionId) =>
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE session_id = ?",
        )
        .get(sessionId).metadata_json,
    );
  assert.equal(metadata("recorded").capture_started_at_ms, capture);
  assert.equal(metadata("imported").capture_started_at_ms, null);
  // Recovery re-catalogs from durable session state without starting a new capture.
  await catalogSessionAudio("recorded", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  assert.equal(metadata("recorded").capture_started_at_ms, capture);
});

test("resumed audio publication keeps the original timeline and clears its recovery marker atomically", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  db.exec("INSERT INTO sessions (id) VALUES ('resumed')");
  putFixtureWav(
    "/fixture/sessions/resumed/audio-resume-abc.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200),
  );
  await recordSessionCaptureStart("resumed", {
    filename: "audio-resume-abc.wav",
    startedAtMs: 123456,
  });
  const before = JSON.parse(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:resumed'",
      )
      .get().value_json,
  );
  assert.equal(before.filename, "audio-resume-abc.wav");
  await catalogSessionAudio("resumed", {
    source: "recording",
    filename: "audio-resume-abc.wav",
    contentType: "audio/wav",
  });
  const audio = db
    .prepare(
      "SELECT relative_path, metadata_json FROM session_attachments WHERE session_id = 'resumed'",
    )
    .get();
  assert.equal(audio.relative_path, "audio-resume-abc.wav");
  assert.equal(JSON.parse(audio.metadata_json).capture_started_at_ms, 123456);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:resumed'",
      )
      .get(),
    undefined,
  );
});

test("startup recovers appended audio even when the session already has a saved recording", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  db.exec("INSERT INTO sessions (id) VALUES ('interrupted')");
  putFixtureWav(
    "/fixture/sessions/interrupted/audio.wav",
    wavHeader(1600, 16000, 1),
    new Uint8Array(1600),
  );
  await catalogSessionAudio("interrupted", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  db.exec(
    "UPDATE session_attachments SET cloud_sync_enabled = 0, metadata_json = json_set(metadata_json, '$.custom', 'preserved') WHERE session_id = 'interrupted'",
  );
  await recordSessionCaptureStart("interrupted", {
    filename: "audio-resume-abc.wav",
    startedAtMs: 123456,
    previousSizeBytes: 1644,
    previousDurationMs: 50,
    continuationTranscriptId: "live-partial-1",
  });
  putFixtureWav(
    "/fixture/sessions/interrupted/audio-resume-abc.wav",
    wavHeader(1600, 16000, 1),
    new Uint8Array(3200),
  );
  assert.equal(await recoverInterruptedRecordings(null), 1);
  const saved = db
    .prepare(
      "SELECT relative_path, metadata_json, cloud_sync_enabled FROM session_attachments WHERE session_id = 'interrupted'",
    )
    .get();
  assert.equal(saved.relative_path, "audio-resume-abc.wav");
  assert.equal(JSON.parse(saved.metadata_json).capture_started_at_ms, 123456);
  assert.equal(JSON.parse(saved.metadata_json).custom, "preserved");
  assert.equal(saved.cloud_sync_enabled, 0);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:interrupted'",
      )
      .get(),
    undefined,
  );
  const continuation = JSON.parse(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:interrupted'",
      )
      .get().value_json,
  );
  assert.deepEqual(continuation, {
    filename: "audio-resume-abc.wav",
    offsetBytes: 1644,
    offsetMs: 50,
    replaceTranscriptId: "live-partial-1",
  });
  const repaired = globalThis.recoveryFiles.get(
    "/fixture/sessions/interrupted/audio-resume-abc.wav",
  );
  assert.equal(new DataView(repaired.buffer).getUint32(40, true), 3200);
});

test("a crash before resumed PCM arrives preserves the original transcript and catalog", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  db.exec(
    "INSERT INTO sessions (id) VALUES ('empty-resume'); INSERT INTO transcripts (id, session_id, words_json) VALUES ('edited', 'empty-resume', '[{\"text\":\"Corrected\"}]');",
  );
  putFixtureWav(
    "/fixture/sessions/empty-resume/audio.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200),
  );
  await catalogSessionAudio("empty-resume", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  db.exec(
    "UPDATE session_attachments SET metadata_json = json_set(metadata_json, '$.transcript_status', 'complete') WHERE session_id = 'empty-resume'",
  );
  await recordSessionCaptureStart("empty-resume", {
    filename: "audio-resume-abc.wav",
    startedAtMs: 123456,
    previousSizeBytes: 3244,
  });
  putFixtureWav(
    "/fixture/sessions/empty-resume/audio-resume-abc.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200),
  );
  assert.equal(await recoverInterruptedRecordings(null), 0);
  const audio = db
    .prepare(
      "SELECT relative_path, metadata_json FROM session_attachments WHERE session_id = 'empty-resume'",
    )
    .get();
  assert.equal(audio.relative_path, "audio.wav");
  assert.equal(JSON.parse(audio.metadata_json).transcript_status, "complete");
  assert.equal(
    db
      .prepare(
        "SELECT words_json FROM transcripts WHERE id = 'edited' AND deleted_at IS NULL",
      )
      .get().words_json,
    '[{"text":"Corrected"}]',
  );
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:empty-resume'",
      )
      .get(),
    undefined,
  );
  assert.equal(
    globalThis.recoveryFiles.has(
      "/fixture/sessions/empty-resume/audio-resume-abc.wav",
    ),
    false,
  );
});

test("a partial-frame crash during resumed recording discards the unchanged copy and preserves edited transcripts", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  db.exec(
    "INSERT INTO sessions (id) VALUES ('partial-resume'); INSERT INTO transcripts (id, session_id, words_json) VALUES ('edited-partial', 'partial-resume', '[{\"text\":\"Corrected\"}]');",
  );
  putFixtureWav(
    "/fixture/sessions/partial-resume/audio.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200),
  );
  await catalogSessionAudio("partial-resume", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  db.exec(
    "UPDATE session_attachments SET metadata_json = json_set(metadata_json, '$.transcript_status', 'complete') WHERE session_id = 'partial-resume'",
  );
  await recordSessionCaptureStart("partial-resume", {
    filename: "audio-resume-def.wav",
    startedAtMs: 123456,
    previousSizeBytes: 3244,
  });
  putFixtureWav(
    "/fixture/sessions/partial-resume/audio-resume-def.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3201),
  );
  globalThis.recoveryTranscribed = [];
  assert.equal(await recoverInterruptedRecordings(null), 0);
  assert.deepEqual(globalThis.recoveryTranscribed, []);
  const audio = db
    .prepare(
      "SELECT relative_path, metadata_json FROM session_attachments WHERE session_id = 'partial-resume'",
    )
    .get();
  assert.equal(audio.relative_path, "audio.wav");
  assert.equal(JSON.parse(audio.metadata_json).transcript_status, "complete");
  assert.equal(
    db
      .prepare(
        "SELECT words_json FROM transcripts WHERE id = 'edited-partial' AND deleted_at IS NULL",
      )
      .get().words_json,
    '[{"text":"Corrected"}]',
  );
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:partial-resume'",
      )
      .get(),
    undefined,
  );
  assert.equal(
    globalThis.recoveryFiles.has(
      "/fixture/sessions/partial-resume/audio-resume-def.wav",
    ),
    false,
  );
});

test("recovering appended frames plus a trailing partial byte trims the file so a later resume succeeds", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  const { SessionWavWriter } = await import("../audio/session-wav-writer.ts");
  db.exec("INSERT INTO sessions (id) VALUES ('trailing-byte')");
  const originalPcm = new Uint8Array(3200).fill(1);
  putFixtureWav(
    "/fixture/sessions/trailing-byte/audio.wav",
    wavHeader(3200, 16000, 1),
    originalPcm,
  );
  await catalogSessionAudio("trailing-byte", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  await recordSessionCaptureStart("trailing-byte", {
    filename: "audio-resume-123.wav",
    startedAtMs: 5000,
    previousSizeBytes: 3244,
    previousDurationMs: 100,
  });
  const interruptedPcm = new Uint8Array(3203);
  interruptedPcm.set(originalPcm, 0);
  interruptedPcm.set([0x11, 0x22, 0xff], 3200);
  putFixtureWav(
    "/fixture/sessions/trailing-byte/audio-resume-123.wav",
    wavHeader(3200, 16000, 1),
    interruptedPcm,
  );

  assert.equal(await recoverInterruptedRecordings(null), 1);

  const saved = db
    .prepare(
      "SELECT relative_path, size_bytes FROM session_attachments WHERE session_id = 'trailing-byte'",
    )
    .get();
  assert.match(saved.relative_path, /^audio-recovered-[0-9a-f-]+\.wav$/);
  assert.equal(saved.size_bytes, 3246);
  const recoveredPath = `/fixture/sessions/trailing-byte/${saved.relative_path}`;
  const recovered = globalThis.recoveryFiles.get(recoveredPath);
  assert.equal(recovered.length, 3246);
  assert.equal(new DataView(recovered.buffer).getUint32(4, true), 3238);
  assert.equal(new DataView(recovered.buffer).getUint32(40, true), 3202);
  assert.deepEqual(recovered.slice(44, 3244), originalPcm);
  assert.deepEqual(recovered.slice(3244, 3246), new Uint8Array([0x11, 0x22]));
  assert.equal(
    globalThis.recoveryFiles.has(
      "/fixture/sessions/trailing-byte/audio-resume-123.wav",
    ),
    false,
    "superseded interrupted source WAV should be unlinked after catalog publication",
  );
  const continuation = JSON.parse(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:trailing-byte'",
      )
      .get().value_json,
  );
  assert.equal(continuation.filename, saved.relative_path);

  const nextResume = await SessionWavWriter.open(
    "trailing-byte",
    saved.relative_path,
  );
  assert.equal(nextResume.previousSizeBytes, 3246);
  nextResume.append(new Uint8Array([0x33, 0x44]).buffer, 16000, 1);
  const finalized = nextResume.finalize();
  const nextBytes = globalThis.recoveryFiles.get(finalized.path);
  assert.equal(nextBytes.length, 3248);
  assert.deepEqual(
    nextBytes.slice(3244, 3248),
    new Uint8Array([0x11, 0x22, 0x33, 0x44]),
  );
});

test("interrupted recovery copy failure or pre-publication failure keeps the pending source WAV intact for retry", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  t.after(() => {
    globalThis.failWriteMatcher = null;
    globalThis.failHashMatcher = null;
    globalThis.allowOperationalErrors = false;
    globalThis.operationalErrors = [];
  });

  db.exec(
    "INSERT INTO sessions (id, workspace_id) VALUES ('recovery-failure', 'workspace-1')",
  );
  const originalPcm = new Uint8Array(3200).fill(7);
  putFixtureWav(
    "/fixture/sessions/recovery-failure/audio.wav",
    wavHeader(3200, 16000, 1),
    originalPcm,
  );
  await catalogSessionAudio("recovery-failure", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });
  await recordSessionCaptureStart("recovery-failure", {
    filename: "audio-resume-deadbeef.wav",
    startedAtMs: 7000,
    previousSizeBytes: 3244,
    previousDurationMs: 100,
  });
  const interruptedPcm = new Uint8Array(3203);
  interruptedPcm.set(originalPcm, 0);
  interruptedPcm.set([0x44, 0x55, 0xff], 3200);
  const pendingPath =
    "/fixture/sessions/recovery-failure/audio-resume-deadbeef.wav";
  const pendingSnapshot = putFixtureWav(
    pendingPath,
    wavHeader(3200, 16000, 1),
    interruptedPcm,
  ).slice();

  globalThis.allowOperationalErrors = true;
  globalThis.operationalErrors = [];

  // 1. Writing the frame-aligned recovered file fails mid-copy.
  globalThis.failWriteMatcher = (path) => path.includes("audio-recovered-");
  assert.equal(await recoverInterruptedRecordings(null), 0);
  assert.equal(globalThis.operationalErrors.length, 1);
  assert.deepEqual(globalThis.recoveryFiles.get(pendingPath), pendingSnapshot);
  assert.ok(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:recovery-failure'",
      )
      .get(),
    "pending recovery marker must survive copy failure",
  );
  assert.equal(
    [...globalThis.recoveryFiles.keys()].some((path) =>
      path.startsWith("/fixture/sessions/recovery-failure/audio-recovered-"),
    ),
    false,
    "failed recovered output should be cleaned up",
  );

  // 2. Copy succeeds, but publication fails before the catalog transaction commits.
  globalThis.failWriteMatcher = null;
  globalThis.failHashMatcher = (path) => path.includes("audio-recovered-");
  assert.equal(await recoverInterruptedRecordings(null), 0);
  assert.equal(globalThis.operationalErrors.length, 2);
  assert.deepEqual(globalThis.recoveryFiles.get(pendingPath), pendingSnapshot);
  assert.equal(
    db
      .prepare(
        "SELECT relative_path FROM session_attachments WHERE session_id = 'recovery-failure'",
      )
      .get().relative_path,
    "audio.wav",
  );
  assert.ok(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_capture_pending:recovery-failure'",
      )
      .get(),
    "pending recovery marker must survive interruption before catalog publication",
  );
  assert.equal(
    [...globalThis.recoveryFiles.keys()].some((path) =>
      path.startsWith("/fixture/sessions/recovery-failure/audio-recovered-"),
    ),
    false,
    "uncataloged recovered output should be cleaned up on publication failure",
  );

  // 3. Subsequent startup recovery succeeds from the preserved pending source WAV.
  globalThis.failHashMatcher = null;
  globalThis.allowOperationalErrors = false;
  assert.equal(await recoverInterruptedRecordings(null), 1);
  const saved = db
    .prepare(
      "SELECT relative_path, size_bytes FROM session_attachments WHERE session_id = 'recovery-failure'",
    )
    .get();
  assert.match(saved.relative_path, /^audio-recovered-[0-9a-f-]+\.wav$/);
  assert.equal(saved.size_bytes, 3246);
  assert.deepEqual(
    globalThis.recoveryFiles
      .get(`/fixture/sessions/recovery-failure/${saved.relative_path}`)
      .slice(3244, 3246),
    new Uint8Array([0x44, 0x55]),
  );
  assert.equal(globalThis.recoveryFiles.has(pendingPath), false);
});

test("superseded resumed WAVs are retired when unused and retained while an upload or playback reader holds them", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { retainSessionAudioReader } =
    await import("../audio/audio-file-readers.ts");
  const { retireSupersededSessionAudio } =
    await import("./session-audio-retirement.ts");

  db.exec(
    "INSERT INTO sessions (id, workspace_id) VALUES ('retire-test', 'workspace-1')",
  );
  const v1Path = "/fixture/sessions/retire-test/audio.wav";
  const v2Path = "/fixture/sessions/retire-test/audio-resume-1.wav";
  const v3Path = "/fixture/sessions/retire-test/audio-resume-2.wav";
  putFixtureWav(
    v1Path,
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200).fill(1),
  );
  await catalogSessionAudio("retire-test", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
  });

  // Unused superseded WAV is retired immediately after catalog swap.
  putFixtureWav(
    v2Path,
    wavHeader(6400, 16000, 1),
    new Uint8Array(6400).fill(2),
  );
  await catalogSessionAudio("retire-test", {
    source: "recording",
    filename: "audio-resume-1.wav",
    contentType: "audio/wav",
  });
  assert.equal(globalThis.recoveryFiles.has(v1Path), false);
  assert.equal(globalThis.recoveryFiles.has(v2Path), true);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_retired_session_audio:retire-test'",
      )
      .get(),
    undefined,
  );

  // Hold both an active upload job and an active playback reader on v2 before v3 swaps it.
  const startedUpload = db
    .prepare(
      `UPDATE attachment_transfer_jobs
       SET phase = 'preparing'
       WHERE attachment_id = 'session-audio:retire-test'
         AND expected_size_bytes = 6444
         AND phase <> 'completed'`,
    )
    .run();
  assert.equal(startedUpload.changes, 1);
  const releasePlayback = retainSessionAudioReader(
    "retire-test",
    "audio-resume-1.wav",
  );
  putFixtureWav(
    v3Path,
    wavHeader(9600, 16000, 1),
    new Uint8Array(9600).fill(3),
  );
  await catalogSessionAudio("retire-test", {
    source: "recording",
    filename: "audio-resume-2.wav",
    contentType: "audio/wav",
  });
  assert.equal(
    db
      .prepare(
        "SELECT relative_path FROM session_attachments WHERE session_id = 'retire-test'",
      )
      .get().relative_path,
    "audio-resume-2.wav",
  );
  assert.equal(
    globalThis.recoveryFiles.has(v2Path),
    true,
    "superseded WAV must remain on disk while active upload and playback readers reference it",
  );

  // Releasing playback alone still retains v2 while the active upload job is running.
  releasePlayback();
  await retireSupersededSessionAudio("retire-test");
  assert.equal(
    globalThis.recoveryFiles.has(v2Path),
    true,
    "superseded WAV must remain on disk while active upload job is still in progress",
  );

  // Re-acquire playback reader, then complete the upload job: playback alone still retains v2.
  const releasePlayback2 = retainSessionAudioReader(
    "retire-test",
    "audio-resume-1.wav",
  );
  db.exec(`
    UPDATE attachment_transfer_jobs
    SET phase = 'completed'
    WHERE attachment_id = 'session-audio:retire-test'
      AND expected_size_bytes = 6444
  `);
  await retireSupersededSessionAudio("retire-test");
  assert.equal(
    globalThis.recoveryFiles.has(v2Path),
    true,
    "superseded WAV must remain on disk while playback reader holds it",
  );

  // Releasing the last playback reader retires v2 automatically.
  releasePlayback2();
  await new Promise(setImmediate);
  await retireSupersededSessionAudio("retire-test");
  assert.equal(globalThis.recoveryFiles.has(v2Path), false);
  assert.equal(globalThis.recoveryFiles.has(v3Path), true);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_retired_session_audio:retire-test'",
      )
      .get(),
    undefined,
  );
});

test("crash recovery preserves local-only and no-summary policies without auto-transcribing local-only recordings", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { recoverInterruptedRecordings } =
    await import("../audio/recover-recordings.ts");
  db.exec(
    "INSERT INTO sessions (id) VALUES ('crash-local'), ('crash-local-resume'), ('crash-no-summary')",
  );

  // 1. Fresh local-only crash is recovered with opt-out metadata and never auto-transcribed.
  await recordSessionCaptureStart("crash-local", {
    filename: "audio.wav",
    startedAtMs: 1000,
    localOnly: true,
    skipAutoSummary: true,
  });
  putFixtureWav(
    "/fixture/sessions/crash-local/audio.wav",
    wavHeader(0, 16000, 1),
    new Uint8Array(3200).fill(1),
  );

  // 2. Resumed local-only crash over untranscribed take 1 keeps untranscribed offset at 0.
  putFixtureWav(
    "/fixture/sessions/crash-local-resume/audio.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(3200).fill(2),
  );
  await catalogSessionAudio("crash-local-resume", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
    skipAutoTranscription: true,
    skipAutoSummary: true,
  });
  await recordSessionCaptureStart("crash-local-resume", {
    filename: "audio-resume-1111.wav",
    startedAtMs: 2000,
    previousSizeBytes: 3244,
    previousDurationMs: 100,
    transcribedOffsetBytes: 0,
    transcribedOffsetMs: 0,
    localOnly: true,
    skipAutoSummary: true,
  });
  putFixtureWav(
    "/fixture/sessions/crash-local-resume/audio-resume-1111.wav",
    wavHeader(3200, 16000, 1),
    new Uint8Array(6400).fill(3),
  );

  // 3. No-summary crash is recovered, auto-transcribed, and keeps skip_auto_summary persisted.
  await recordSessionCaptureStart("crash-no-summary", {
    filename: "audio.wav",
    startedAtMs: 3000,
    skipAutoSummary: true,
  });
  putFixtureWav(
    "/fixture/sessions/crash-no-summary/audio.wav",
    wavHeader(0, 16000, 1),
    new Uint8Array(3200).fill(4),
  );

  globalThis.recoveryTranscribed = [];
  assert.equal(await recoverInterruptedRecordings(null), 3);
  assert.deepEqual(globalThis.recoveryTranscribed, ["crash-no-summary"]);

  const metadataOf = (sessionId) =>
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE session_id = ?",
        )
        .get(sessionId).metadata_json,
    );
  assert.equal(metadataOf("crash-local").skip_auto_transcription, true);
  assert.equal(metadataOf("crash-local").skip_auto_summary, true);
  assert.equal(metadataOf("crash-local-resume").skip_auto_transcription, true);
  assert.equal(metadataOf("crash-local-resume").skip_auto_summary, true);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:crash-local-resume'",
      )
      .get(),
    undefined,
  );
  assert.equal(
    metadataOf("crash-no-summary").skip_auto_transcription,
    undefined,
  );
  assert.equal(metadataOf("crash-no-summary").skip_auto_summary, true);
});

test("a local take that keeps summaries persists only the transcription opt-out", async () => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  db.exec("INSERT INTO sessions (id) VALUES ('fallback-local')");
  putFixtureWav(
    "/fixture/sessions/fallback-local/audio.wav",
    wavHeader(0, 16000, 1),
    new Uint8Array(3200).fill(5),
  );
  await catalogSessionAudio("fallback-local", {
    source: "recording",
    filename: "audio.wav",
    contentType: "audio/wav",
    skipAutoTranscription: true,
  });
  const metadata = JSON.parse(
    db
      .prepare(
        "SELECT metadata_json FROM session_attachments WHERE session_id = ?",
      )
      .get("fallback-local").metadata_json,
  );
  assert.equal(metadata.skip_auto_transcription, true);
  assert.equal(metadata.skip_auto_summary, undefined);
});
