import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { after, beforeEach, test } from "node:test";

const root = new URL("../", import.meta.url);
const db = new DatabaseSync(":memory:");
const fixture = (globalThis.prepareResumeFixture = {
  db,
  files: new Map(),
  uploaded: [],
  summaries: [],
  storage: new Map(),
  provider: {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  },
  responseBody: JSON.stringify({ text: "Full combined transcript" }),
  uploadWait: null,
});

const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.prepareResumeFixture;
    export default {
      getItem: async (key) => f.storage.get(key) ?? null,
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@/db": `const f = globalThis.prepareResumeFixture;
    export function useLiveQuery() {}
    export async function execute(sql, params = []) {
      return f.db.prepare(sql).all(...params);
    }
    export async function executeTransaction(statements) {
      f.db.exec('BEGIN');
      try {
        const result = statements.map(({ sql, params = [] }) => f.db.prepare(sql).run(...params).changes);
        f.db.exec('COMMIT');
        return result;
      } catch (error) {
        f.db.exec('ROLLBACK');
        throw error;
      }
    }`,
  "expo-file-system": `const f = globalThis.prepareResumeFixture;
    export const Paths = { document: '/resume-fixture' };
    export const FileMode = { ReadOnly: 'r', ReadWrite: 'rw' };
    export class Directory {
      constructor(...parts) {
        this.path = parts.map((p) => (typeof p === 'string' ? p : p.path)).join('/');
      }
      create() {}
    }
    export class File {
      constructor(...parts) {
        this.name = String(parts.at(-1));
        this.path = parts.map((p) => (typeof p === 'string' ? p : p.path)).join('/');
        this.uri = 'file://' + this.path;
      }
      get exists() { return f.files.has(this.path); }
      get size() { return f.files.get(this.path)?.length ?? 0; }
      create(options) {
        if (!options?.overwrite && this.exists) throw new Error('File exists: ' + this.path);
        f.files.set(this.path, new Uint8Array(0));
      }
      delete() { f.files.delete(this.path); }
      async copy(target) {
        const bytes = f.files.get(this.path);
        if (!bytes) throw new Error('Missing file: ' + this.path);
        f.files.set(target.path, bytes.slice());
      }
      open() {
        const path = this.path;
        if (!f.files.has(path)) throw new Error('Missing file: ' + path);
        return {
          offset: 0,
          readBytes(length) {
            const bytes = f.files.get(path) ?? new Uint8Array(0);
            const slice = bytes.slice(this.offset, this.offset + length);
            this.offset += slice.length;
            return slice;
          },
          writeBytes(chunk) {
            const current = f.files.get(path) ?? new Uint8Array(0);
            const next = new Uint8Array(Math.max(current.length, this.offset + chunk.length));
            next.set(current);
            next.set(chunk, this.offset);
            f.files.set(path, next);
            this.offset += chunk.length;
          },
          close() {},
        };
      }
    }`,
  "expo/fetch": `export function fetch() { throw new Error('Unexpected hosted fetch'); }`,
  "react-native": `export const Platform = { OS: 'ios' }; export const AppState = { currentState: 'active' };`,
  "../../modules/speech-transcriber": `export default null;`,
  "@/auth/billing": `export class ProRequiredError extends Error {}`,
  "@/auth/client": `export const supabase = null;`,
  "@/attachment-sync/upload-runner": `export function requestMobileAttachmentUploads() {}`,
  "@/attachment-sync/upload-store": `export function requeueMobileAttachmentUpload() {}`,
  "@/lib/ids": `import { randomUUID } from 'node:crypto';
    export const id = randomUUID;
    export const nowIso = () => new Date().toISOString();`,
  "@/lib/env": `export const env = { apiUrl: 'https://api.anarlog.test' };`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError() {}`,
  "@/settings/providers": `export async function resolveProvider() { return globalThis.prepareResumeFixture.provider; }`,
  "@/settings/preferences": `export async function readPreferences() {
    return { ai_language: 'en', spoken_languages: [], personalization_dictionary_terms: [] };
  }`,
  "./file-sha256": `export async function hashFileSha256(file) {
    const handle = file.open();
    let size = 0;
    try {
      while (true) {
        const chunk = handle.readBytes(65536);
        if (!chunk.length) break;
        size += chunk.length;
      }
    } finally { handle.close(); }
    return { sha256: String(size).padStart(64, '0'), sizeBytes: size };
  }`,
  "./provider-transcription": `export async function requestProviderTranscription(file, _contentType, _provider, _preferences, signal) {
    const f = globalThis.prepareResumeFixture;
    f.uploaded.push({ path: file.path, bytes: f.files.get(file.path).slice() });
    if (f.uploadWait) {
      await new Promise((resolve, reject) => {
        if (signal.aborted) {
          reject(new Error('Aborted'));
          return;
        }
        const onAbort = () => reject(new Error('Aborted'));
        signal.addEventListener('abort', onAbort, { once: true });
        f.uploadWait.then(() => {
          signal.removeEventListener('abort', onAbort);
          resolve();
        });
      });
    }
    return { status: 200, body: f.responseBody };
  }`,
  "./summarize": `export function generateSummaryAfterTranscription(sessionId) {
    globalThis.prepareResumeFixture.summaries.push(sessionId);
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
    if (specifier.startsWith(".") && context.parentURL?.startsWith(root.href)) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

for (const name of [
  "20260710223922_canonical_data_model.sql",
  "20260717140000_attachment_local_state.sql",
  "20260717150000_attachment_transfer_jobs.sql",
  "20260717170000_attachment_cloud_sync_intent.sql",
  "20260717120000_e2ee_replica.sql",
  "20260723120000_e2ee_dirty_rows.sql",
  "20260909140000_e2ee_edit_conflicts.sql",
  "20260916043000_local_library_connections.sql",
]) {
  db.exec(
    readFileSync(
      new URL(`../../../../crates/db-app/migrations/${name}`, import.meta.url),
      "utf8",
    ),
  );
}

const { prepareSessionRecording, RecordingResumeError } =
  await import("./prepare-session-recording.ts");
const { recordSessionCaptureStart, catalogSessionAudio } =
  await import("../data/audio-catalog.ts");
const { retryPendingTranscriptions, transcribeSession } =
  await import("../data/transcribe.ts");
const { grantAiDataSharingConsent, revokeAiDataSharingConsent } =
  await import("../settings/privacy-store.ts");

after(() => {
  hooks.deregister();
  db.close();
  delete globalThis.prepareResumeFixture;
});

beforeEach(async () => {
  fixture.files.clear();
  fixture.uploaded = [];
  fixture.summaries = [];
  fixture.uploadWait = null;
  fixture.responseBody = JSON.stringify({ text: "Full combined transcript" });
  db.exec(`
    DELETE FROM attachment_transfer_jobs;
    DELETE FROM attachment_local_state;
    DELETE FROM session_attachments;
    DELETE FROM transcripts;
    DELETE FROM app_settings;
    DELETE FROM sessions;
  `);
  await revokeAiDataSharingConsent();
});

test("local-only recording resumes locally without marking audio complete and later manual transcription covers both takes", async () => {
  db.exec("INSERT INTO sessions (id) VALUES ('local-resume')");

  // Take 1: local-only recording (100 ms = 3200 PCM bytes).
  const first = await prepareSessionRecording("local-resume", {
    localOnly: true,
  });
  assert.equal(first.transcribedOffset, null);
  await recordSessionCaptureStart("local-resume", {
    filename: first.writer.file.name,
    startedAtMs: 1000,
    previousSizeBytes: 0,
    previousDurationMs: 0,
    localOnly: true,
    skipAutoSummary: true,
  });
  const take1Pcm = new Uint8Array(3200).fill(11);
  first.writer.append(take1Pcm.buffer, 16_000, 1);
  first.writer.finalize();
  await catalogSessionAudio("local-resume", {
    source: "recording",
    filename: first.writer.file.name,
    contentType: "audio/wav",
    skipAutoTranscription: true,
    skipAutoSummary: true,
  });

  const afterTake1 = JSON.parse(
    db
      .prepare(
        "SELECT metadata_json FROM session_attachments WHERE session_id = 'local-resume'",
      )
      .get().metadata_json,
  );
  assert.equal(afterTake1.transcript_status, "processing");
  assert.equal(afterTake1.skip_auto_transcription, true);
  assert.equal(afterTake1.skip_auto_summary, true);

  // Granting STT consent elsewhere must NOT auto-transcribe the local-only recording.
  await grantAiDataSharingConsent(["stt:openai"]);
  await retryPendingTranscriptions();
  assert.equal(fixture.uploaded.length, 0);

  // Take 2: real prepareSessionRecording allows local-only resume while keeping untranscribed offset at 0.
  const second = await prepareSessionRecording("local-resume", {
    localOnly: true,
  });
  assert.equal(second.startedAtMs, 1000);
  assert.equal(second.writer.previousSizeBytes, 3244);
  assert.equal(second.writer.previousDurationMs, 100);
  assert.equal(second.transcribedOffset, null);

  await recordSessionCaptureStart("local-resume", {
    filename: second.writer.file.name,
    startedAtMs: second.startedAtMs,
    previousSizeBytes: second.writer.previousSizeBytes,
    previousDurationMs: Math.round(second.writer.previousDurationMs),
    transcribedOffsetBytes: 0,
    transcribedOffsetMs: 0,
    localOnly: true,
    skipAutoSummary: true,
  });
  const take2Pcm = new Uint8Array(6400).fill(22);
  second.writer.append(take2Pcm.buffer, 16_000, 1);
  second.writer.finalize();
  await catalogSessionAudio("local-resume", {
    source: "recording",
    filename: second.writer.file.name,
    contentType: "audio/wav",
    skipAutoTranscription: true,
    skipAutoSummary: true,
  });

  const afterTake2 = JSON.parse(
    db
      .prepare(
        "SELECT metadata_json FROM session_attachments WHERE session_id = 'local-resume'",
      )
      .get().metadata_json,
  );
  assert.equal(afterTake2.transcript_status, "processing");
  assert.equal(afterTake2.skip_auto_transcription, true);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:local-resume'",
      )
      .get(),
    undefined,
  );

  // Scheduled retries still skip the resumed local-only recording.
  await retryPendingTranscriptions();
  assert.equal(fixture.uploaded.length, 0);

  // Explicit manual Transcribe uploads BOTH takes (all 9644 bytes) and skips automatic summary.
  await transcribeSession("local-resume");
  assert.equal(fixture.uploaded.length, 1);
  assert.equal(fixture.uploaded[0].bytes.length, 44 + 3200 + 6400);
  assert.deepEqual(fixture.uploaded[0].bytes.slice(44, 3244), take1Pcm);
  assert.deepEqual(fixture.uploaded[0].bytes.slice(3244), take2Pcm);
  assert.equal(fixture.summaries.length, 0);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_auto_summary_pending:local-resume'",
      )
      .get(),
    undefined,
  );
  const afterManual = JSON.parse(
    db
      .prepare(
        "SELECT metadata_json FROM session_attachments WHERE session_id = 'local-resume'",
      )
      .get().metadata_json,
  );
  assert.equal(afterManual.transcript_status, "complete");
  assert.equal(afterManual.skip_auto_transcription, undefined);
  assert.equal(afterManual.skip_auto_summary, true);
});

test("resuming a transcribed recording twice in local-only mode retains the transcribed boundary so manual transcription covers both appended takes", async () => {
  db.exec("INSERT INTO sessions (id) VALUES ('partial-local')");

  // Take 1: completed audio (100 ms = 3200 PCM bytes) with its transcript.
  const first = await prepareSessionRecording("partial-local", {
    localOnly: false,
  });
  await recordSessionCaptureStart("partial-local", {
    filename: first.writer.file.name,
    startedAtMs: 1000,
  });
  first.writer.append(new Uint8Array(3200).fill(1).buffer, 16_000, 1);
  first.writer.finalize();
  await catalogSessionAudio("partial-local", {
    source: "recording",
    filename: first.writer.file.name,
    contentType: "audio/wav",
  });
  db.exec(`
    INSERT INTO transcripts (id, session_id, source, started_at_ms, ended_at_ms, words_json)
      VALUES ('take1-transcript', 'partial-local', 'live_capture', 1000, 1100, '[{"text":"Take one","start_ms":0,"end_ms":100}]');
    UPDATE session_attachments
      SET metadata_json = json_set(metadata_json, '$.transcript_status', 'complete')
      WHERE session_id = 'partial-local';
  `);

  // Take 2: resume in local-only mode (adds 100 ms = 3200 PCM bytes).
  const second = await prepareSessionRecording("partial-local", {
    localOnly: true,
  });
  assert.deepEqual(second.transcribedOffset, {
    offsetBytes: 3244,
    offsetMs: 100,
  });
  const take2Pcm = new Uint8Array(3200).fill(2);
  second.writer.append(take2Pcm.buffer, 16_000, 1);
  second.writer.finalize();
  await catalogSessionAudio("partial-local", {
    source: "recording",
    filename: second.writer.file.name,
    contentType: "audio/wav",
    continuation: second.transcribedOffset,
    skipAutoTranscription: true,
    skipAutoSummary: true,
  });

  // Take 3: resume in local-only mode again (adds 100 ms = 3200 PCM bytes);
  // transcribedOffset must remain at Take 1's end (3244 / 100ms), NOT Take 2's end (6444 / 200ms).
  const third = await prepareSessionRecording("partial-local", {
    localOnly: true,
  });
  assert.equal(third.writer.previousSizeBytes, 6444);
  assert.equal(third.writer.previousDurationMs, 200);
  assert.deepEqual(third.transcribedOffset, {
    offsetBytes: 3244,
    offsetMs: 100,
  });
  const take3Pcm = new Uint8Array(3200).fill(3);
  third.writer.append(take3Pcm.buffer, 16_000, 1);
  third.writer.finalize();
  await catalogSessionAudio("partial-local", {
    source: "recording",
    filename: third.writer.file.name,
    contentType: "audio/wav",
    continuation: third.transcribedOffset,
    skipAutoTranscription: true,
    skipAutoSummary: true,
  });

  // Later manual transcription uploads BOTH Take 2 and Take 3 (6400 bytes) while keeping Take 1's transcript.
  await grantAiDataSharingConsent(["stt:openai"]);
  fixture.responseBody = JSON.stringify({ text: "Take two and three" });
  await transcribeSession("partial-local");

  assert.equal(fixture.uploaded.length, 1);
  assert.equal(fixture.uploaded[0].bytes.length, 44 + 3200 + 3200);
  assert.deepEqual(fixture.uploaded[0].bytes.slice(44, 3244), take2Pcm);
  assert.deepEqual(fixture.uploaded[0].bytes.slice(3244), take3Pcm);
  const transcripts = db
    .prepare(
      "SELECT id, started_at_ms, words_json FROM transcripts WHERE session_id = 'partial-local' AND deleted_at IS NULL ORDER BY started_at_ms",
    )
    .all();
  assert.equal(transcripts.length, 2);
  assert.equal(transcripts[0].id, "take1-transcript");
  assert.equal(transcripts[1].started_at_ms, 1100);
  assert.deepEqual(
    JSON.parse(transcripts[1].words_json).map((word) => word.text),
    ["Take", "two", "and", "three"],
  );
});

test("prepareSessionRecording preserves missing-file, incompatible-WAV, in-flight transcription, and non-local resume guards", async () => {
  db.exec(
    "INSERT INTO sessions (id) VALUES ('missing-local'), ('missing-disk'), ('bad-wav'), ('inflight'), ('pending-ai'), ('ai-resume-local')",
  );

  // Helper to seed a local-only WAV attachment.
  const seedLocalOnly = async (sessionId, extra = {}) => {
    const prepared = await prepareSessionRecording(sessionId, {
      localOnly: true,
    });
    await recordSessionCaptureStart(sessionId, {
      filename: prepared.writer.file.name,
      startedAtMs: 5000,
      localOnly: extra.skipAutoTranscription ?? true,
    });
    prepared.writer.append(new Uint8Array(3200).fill(9).buffer, 16_000, 1);
    prepared.writer.finalize();
    await catalogSessionAudio(sessionId, {
      source: "recording",
      filename: prepared.writer.file.name,
      contentType: "audio/wav",
      skipAutoTranscription: extra.skipAutoTranscription ?? true,
      skipAutoSummary: extra.skipAutoSummary ?? true,
    });
    return prepared.writer.file;
  };

  // 1. Missing local availability in DB is rejected even in local-only mode.
  await seedLocalOnly("missing-local");
  db.exec(
    "DELETE FROM attachment_local_state WHERE session_id = 'missing-local'",
  );
  await assert.rejects(
    prepareSessionRecording("missing-local", { localOnly: true }),
    RecordingResumeError,
  );

  // 2. Missing file on disk is rejected even in local-only mode.
  const missingDiskFile = await seedLocalOnly("missing-disk");
  fixture.files.delete(missingDiskFile.path);
  await assert.rejects(
    prepareSessionRecording("missing-disk", { localOnly: true }),
    RecordingResumeError,
  );

  // 3. Corrupt/incompatible audio file is rejected even in local-only mode.
  const badWavFile = await seedLocalOnly("bad-wav");
  fixture.files.set(badWavFile.path, new Uint8Array(128).fill(0xff));
  await assert.rejects(
    prepareSessionRecording("bad-wav", { localOnly: true }),
    RecordingResumeError,
  );

  // 4. In-flight transcription blocks local-only resume.
  await seedLocalOnly("inflight");
  await grantAiDataSharingConsent(["stt:openai"]);
  let releaseUpload;
  fixture.uploadWait = new Promise((resolve) => {
    releaseUpload = resolve;
  });
  const inflightTask = transcribeSession("inflight");
  await new Promise(setImmediate);
  await assert.rejects(
    prepareSessionRecording("inflight", { localOnly: true }),
    (error) =>
      error instanceof RecordingResumeError &&
      /Wait for transcription to finish/.test(error.message),
  );
  releaseUpload();
  fixture.uploadWait = null;
  await inflightTask;

  // 5. Non-local-only pending audio cannot resume in local-only mode.
  await seedLocalOnly("pending-ai", {
    skipAutoTranscription: false,
    skipAutoSummary: false,
  });
  await assert.rejects(
    prepareSessionRecording("pending-ai", { localOnly: true }),
    RecordingResumeError,
  );

  // 6. Untranscribed local-only audio cannot resume with live transcription enabled (localOnly: false).
  await seedLocalOnly("ai-resume-local");
  await assert.rejects(
    prepareSessionRecording("ai-resume-local", { localOnly: false }),
    RecordingResumeError,
  );
});
