import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";

const root = new URL("../", import.meta.url);
const fixture = (globalThis.transcriptionRetryFixture = {
  db: null,
  files: new Map(),
  uploaded: [],
  sessionId: "live-only-recording",
  provider: {
    provider: "dashscope",
    model: "qwen3-asr-flash-realtime",
    apiKey: "synthetic-key",
  },
  pending: true,
  captureStartedAt: 1730000000000,
  resolutions: 0,
  requests: 0,
  transactions: [],
  failures: [],
  summaries: [],
  requestError: null,
  responseBody: null,
});
const mocks = {
  "./summarize": `export function generateSummaryAfterTranscription(sessionId) { globalThis.transcriptionRetryFixture.summaries.push(sessionId); }`,
  "expo-file-system": `export const Paths = {document: '/synthetic'}; export const FileMode = {ReadOnly: 'r', ReadWrite: 'rw'};
    export class File {
      constructor(...parts) {
        this.name = String(parts.at(-1));
        this.path = parts.map(p => typeof p === 'string' ? p : p.path).join('/');
        this.uri = 'file://' + this.path;
      }
      get exists() {
        const f = globalThis.transcriptionRetryFixture;
        return f.files.size > 0 ? f.files.has(this.path) : true;
      }
      get size() {
        const f = globalThis.transcriptionRetryFixture;
        return f.files.size > 0 ? (f.files.get(this.path)?.length ?? 0) : 1024;
      }
      create(options) {
        const f = globalThis.transcriptionRetryFixture;
        if (!options?.overwrite && f.files.has(this.path)) throw new Error('File exists');
        f.files.set(this.path, new Uint8Array(0));
      }
      delete() { globalThis.transcriptionRetryFixture.files.delete(this.path); }
      open() {
        const path = this.path;
        const f = globalThis.transcriptionRetryFixture;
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
  "expo/fetch": `export function fetch() { throw new Error('Unexpected hosted request'); }`,
  "react-native": `export const Platform = {OS: 'ios'};`,
  "@/auth/billing": `export class ProRequiredError extends Error {}`,
  "@/db": `const f = globalThis.transcriptionRetryFixture;
    export async function execute(sql, params) {
      if (f.db) return f.db.prepare(sql).all(...params);
      if (!f.pending) return [];
      if (sql.includes('SELECT attachment.session_id')) return [{session_id: f.sessionId}];
      return [{content_type: 'audio/wav', size_bytes: 1024, local_relative_path: 'audio.wav', capture_started_at_ms: f.captureStartedAt}];
    }
    export async function executeTransaction(statements) {
      f.transactions.push(statements);
      if (f.db) {
        f.db.exec('BEGIN');
        try {
          const result = statements.map(({sql, params}) => f.db.prepare(sql).run(...params).changes);
          f.db.exec('COMMIT');
          return result;
        } catch (error) {
          f.db.exec('ROLLBACK');
          throw error;
        }
      }
      f.pending = false;
    }
  `,
  "@/settings/providers": `export async function resolveProvider() { const f = globalThis.transcriptionRetryFixture; f.resolutions++; return f.provider; }`,
  "@/settings/preferences": `export async function readPreferences() { return {ai_language: 'en', spoken_languages: [], personalization_dictionary_terms: []}; }`,
  "@/lib/ids": `import {randomUUID} from 'node:crypto'; export const id = randomUUID; export const nowIso = () => new Date().toISOString();`,
  "@/lib/env": `export const env = {apiUrl: 'https://api.anarlog.test'};`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError(error) { globalThis.transcriptionRetryFixture.failures.push(error); }`,
  "./provider-transcription": `export async function requestProviderTranscription(file) {
    const f = globalThis.transcriptionRetryFixture; f.requests++;
    if (f.files.has(file.path)) {
      f.uploaded.push({ path: file.path, bytes: f.files.get(file.path).slice() });
    }
    if (f.requestError) throw f.requestError;
    return {status: 200, body: f.responseBody ?? JSON.stringify({text: 'Recovered recording'})};
  }`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/"))
      return {
        url: new URL(`${specifier.slice(2)}.ts`, root).href,
        shortCircuit: true,
      };
    if (specifier.startsWith(".") && context.parentURL?.startsWith(root.href)) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const { retryPendingTranscriptions, transcribeSession } =
  await import("./transcribe.ts");
const { beginMobileCapture, endMobileCapture } =
  await import("../audio/capture-lifecycle.ts");

test("live-only recordings stop automatic retries but can be recovered manually with another provider", async () => {
  await transcribeSession(fixture.sessionId);
  assert.equal(fixture.failures.at(-1).code, "stt_live_only");
  assert.equal(fixture.pending, true);
  assert.equal(fixture.requests, 0);
  assert.deepEqual(fixture.summaries, []);
  assert.equal(fixture.resolutions, 1);

  await retryPendingTranscriptions();
  await retryPendingTranscriptions();
  assert.equal(fixture.resolutions, 1);
  assert.equal(fixture.failures.length, 1);

  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  await transcribeSession(fixture.sessionId);
  assert.equal(fixture.requests, 1);
  assert.equal(fixture.transactions.length, 1);
  assert.equal(fixture.pending, false);
  const persistedTranscript = fixture.transactions
    .at(-1)
    .find(({ sql }) => sql.includes("INSERT INTO transcripts"));
  assert.equal(persistedTranscript.params[4], fixture.captureStartedAt);
  assert.ok(fixture.summaries.includes(fixture.sessionId));
});

test("temporary request failures remain eligible for automatic retry", async () => {
  fixture.sessionId = "transient-recording";
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.pending = true;
  fixture.requestError = new Error("Temporary connection failure");
  const requests = fixture.requests;
  await transcribeSession(fixture.sessionId);
  assert.equal(fixture.pending, true);
  assert.equal(fixture.requests, requests + 1);

  fixture.requestError = null;
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requests + 2);
  assert.equal(fixture.pending, false);
  assert.ok(fixture.summaries.includes(fixture.sessionId));
});

test("batch retry cannot replace transcripts while a resumed capture is still being saved", async () => {
  fixture.sessionId = "resuming";
  fixture.pending = true;
  const requests = fixture.requests;
  beginMobileCapture(fixture.sessionId);
  try {
    await retryPendingTranscriptions();
    assert.equal(fixture.requests, requests);
    assert.equal(fixture.pending, true);
  } finally {
    endMobileCapture(fixture.sessionId);
  }
  await transcribeSession(fixture.sessionId);
  assert.equal(fixture.pending, false);
});

test("resumed batch transcription slices only appended audio, preserves edited transcripts, and supports explicit full re-transcribe", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    fixture.uploaded = [];
    fixture.responseBody = null;
    db.close();
  });
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717140000_attachment_local_state.sql",
  ]) {
    db.exec(
      readFileSync(
        new URL(
          `../../../../crates/db-app/migrations/${name}`,
          import.meta.url,
        ),
        "utf8",
      ),
    );
  }
  const originalPcm = new Uint8Array(3200).fill(1);
  const appendedPcm = new Uint8Array(6400).fill(2);
  const combined = new Uint8Array(44 + originalPcm.length + appendedPcm.length);
  combined.set(wavHeader(originalPcm.length + appendedPcm.length, 16000, 1), 0);
  combined.set(originalPcm, 44);
  combined.set(appendedPcm, 44 + originalPcm.length);
  const combinedPath = "/synthetic/sessions/resumed-batch/audio-resume-1.wav";
  fixture.files.set(combinedPath, combined);
  fixture.uploaded = [];
  fixture.db = db;
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Appended words" });

  db.exec(`
    INSERT INTO sessions (id) VALUES ('resumed-batch');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES (
      'session-audio:resumed-batch', 'resumed-batch', 'audio-resume-1.wav',
      'audio-resume-1.wav', 'audio/wav', 9644, 'session_audio', 'primary',
      '{"transcript_status":"processing","capture_started_at_ms":1000}'
    );
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
      VALUES ('session-audio:resumed-batch', 'resumed-batch', 'audio-resume-1.wav', 'present');
    INSERT INTO transcripts (id, session_id, source, started_at_ms, words_json)
      VALUES
        ('edited-original', 'resumed-batch', 'live_capture', 1000, '[{"text":"Corrected Name","start_ms":0,"end_ms":500}]'),
        ('unfinished-live', 'resumed-batch', 'live_capture', 1100, '[{"text":"Half","start_ms":0,"end_ms":100}]');
    INSERT INTO app_settings (id, value_json)
      VALUES (
        'mobile_transcription_continuation:resumed-batch',
        '{"filename":"audio-resume-1.wav","offsetBytes":3244,"offsetMs":100,"replaceTranscriptId":"unfinished-live"}'
      );
  `);

  await transcribeSession("resumed-batch");

  assert.equal(fixture.uploaded.length, 1);
  const uploadedSlice = fixture.uploaded[0];
  assert.notEqual(uploadedSlice.path, combinedPath);
  assert.equal(uploadedSlice.bytes.length, 44 + appendedPcm.length);
  assert.equal(
    new DataView(uploadedSlice.bytes.buffer).getUint32(40, true),
    appendedPcm.length,
  );
  assert.deepEqual(uploadedSlice.bytes.slice(44), appendedPcm);
  assert.equal(
    fixture.files.has(uploadedSlice.path),
    false,
    "temporary continuation WAV should be cleaned up after upload",
  );

  const activeRows = db
    .prepare(
      "SELECT id, source, started_at_ms, words_json FROM transcripts WHERE session_id = 'resumed-batch' AND deleted_at IS NULL ORDER BY started_at_ms, id",
    )
    .all();
  assert.equal(activeRows.length, 2);
  assert.equal(activeRows[0].id, "edited-original");
  assert.equal(JSON.parse(activeRows[0].words_json)[0].text, "Corrected Name");
  assert.equal(activeRows[1].source, "batch_transcription");
  assert.equal(activeRows[1].started_at_ms, 1100);
  assert.deepEqual(
    JSON.parse(activeRows[1].words_json).map((word) => word.text),
    ["Appended", "words"],
  );
  const tombstoned = db
    .prepare("SELECT deleted_at FROM transcripts WHERE id = 'unfinished-live'")
    .get();
  assert.ok(tombstoned.deleted_at);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:resumed-batch'",
      )
      .get(),
    undefined,
  );

  // Explicit whole-session replacement still transcribes the entire combined WAV.
  fixture.responseBody = JSON.stringify({ text: "Full replacement" });
  await transcribeSession("resumed-batch", { replaceAll: true });
  assert.equal(fixture.uploaded.length, 2);
  assert.equal(fixture.uploaded[1].path, combinedPath);
  assert.equal(fixture.uploaded[1].bytes.length, combined.length);
  const replacedRows = db
    .prepare(
      "SELECT started_at_ms, words_json FROM transcripts WHERE session_id = 'resumed-batch' AND deleted_at IS NULL",
    )
    .all();
  assert.equal(replacedRows.length, 1);
  assert.equal(replacedRows[0].started_at_ms, 1000);
  assert.deepEqual(
    JSON.parse(replacedRows[0].words_json).map((word) => word.text),
    ["Full", "replacement"],
  );
});
