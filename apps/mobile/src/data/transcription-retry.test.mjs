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
  hostedUploads: [],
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
  audioSeconds: 0,
  playersOpened: 0,
  transactions: [],
  failures: [],
  summaries: [],
  requestError: null,
  responseBody: null,
  preferencesWait: null,
  uploadWait: null,
  lastUploadSignal: null,
  storage: new Map(),
  finishedOnDevice: [],
  appState: "active",
});
const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.transcriptionRetryFixture;
    export default {
      getItem: async (key) => f.storage.get(key) ?? null,
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "./summarize": `export function generateSummaryAfterTranscription(sessionId) { globalThis.transcriptionRetryFixture.summaries.push(sessionId); }`,
  "expo-audio": `export function createAudioPlayer() {
    const f = globalThis.transcriptionRetryFixture;
    f.playersOpened++;
    return {
      isLoaded: true,
      duration: f.audioSeconds,
      addListener: () => ({ remove() {} }),
      remove() { f.playersOpened--; },
    };
  }`,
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
        if (f.files.size === 0) return 1024;
        const entry = f.files.get(this.path);
        if (!entry) return 0;
        return entry instanceof Uint8Array ? entry.length : entry.size;
      }
      create(options) {
        const f = globalThis.transcriptionRetryFixture;
        if (!options?.overwrite && f.files.has(this.path)) throw new Error('File exists');
        f.files.set(this.path, new Uint8Array(0));
      }
      delete() { globalThis.transcriptionRetryFixture.files.delete(this.path); }
      async upload(_url, options) {
        globalThis.transcriptionRetryFixture.hostedUploads.push(options.headers);
        return { status: 200, headers: {}, body: JSON.stringify({ results: { channels: [{ alternatives: [{ transcript: 'Recovered recording' }] }] } }) };
      }
      open() {
        const path = this.path;
        const f = globalThis.transcriptionRetryFixture;
        if (!f.files.has(path)) throw new Error('Missing file: ' + path);
        return {
          offset: 0,
          readBytes(length) {
            const entry = f.files.get(path);
            if (entry && !(entry instanceof Uint8Array)) {
              const slice = entry.read(this.offset, length);
              this.offset += slice.length;
              return slice;
            }
            const bytes = entry ?? new Uint8Array(0);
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
  "react-native": `export const Platform = {OS: 'ios'};
    export const AppState = { get currentState() { return globalThis.transcriptionRetryFixture.appState; } };`,
  "../../modules/speech-transcriber": `const f = globalThis.transcriptionRetryFixture;
    export default {
      isAvailable: () => f.onDevice?.available === true,
      transcribeFile: (uri, language) => f.onDevice.transcribe(uri, language),
      finishTranscription: (job) => {
        f.finishedOnDevice.push({ job, transactions: f.transactions.length });
      },
    };`,
  "@/auth/billing": `export class ProRequiredError extends Error {}`,
  "@/auth/client": `export const supabase = null;`,
  "@/db": `const f = globalThis.transcriptionRetryFixture;
    export async function execute(sql, params) {
      if (f.db) return f.db.prepare(sql).all(...params);
      if (!f.pending) return [];
      if (sql.includes('SELECT attachment.session_id'))
        return JSON.parse(params.at(-1)).includes(f.sessionId) ? [] : [{session_id: f.sessionId}];
      return [{content_type: 'audio/wav', size_bytes: 1024, local_relative_path: 'audio.wav', capture_started_at_ms: f.captureStartedAt}];
    }
    export async function executeTransaction(statements) {
      f.transactions.push(statements);
      if (f.db) {
        f.db.exec('BEGIN');
        try {
          const result = statements.map(({sql, params, expectedRowsAffected}) => {
            const changes = f.db.prepare(sql).run(...params).changes;
            if (expectedRowsAffected !== undefined && changes !== expectedRowsAffected)
              throw new Error('Unexpected rows affected');
            return changes;
          });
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
  "@/settings/preferences": `export async function readPreferences() {
    const f = globalThis.transcriptionRetryFixture;
    if (f.preferencesWait) await f.preferencesWait;
    return {ai_language: f.language ?? 'en', spoken_languages: [], personalization_dictionary_terms: []};
  }`,
  "@/lib/ids": `import {randomUUID} from 'node:crypto'; export const id = randomUUID; export const nowIso = () => new Date().toISOString();`,
  "@/lib/env": `export const env = {apiUrl: 'https://api.anarlog.test'};`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError(error) { globalThis.transcriptionRetryFixture.failures.push(error); }`,
  "./provider-transcription": `export async function requestProviderTranscription(file, _contentType, _provider, _preferences, signal) {
    const f = globalThis.transcriptionRetryFixture; f.requests++;
    f.lastUploadSignal = signal;
    if (f.files.has(file.path)) {
      f.uploaded.push({ path: file.path, bytes: f.files.get(file.path).slice() });
    }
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

const {
  getTranscriptionSetupFailure,
  retryPendingOnDeviceTranscriptions,
  retryPendingTranscriptions,
  transcribeSession,
} = await import("./transcribe.ts");
const { beginMobileCapture, endMobileCapture } =
  await import("../audio/capture-lifecycle.ts");
const { grantAiDataSharingConsent, revokeAiDataSharingConsent } =
  await import("../settings/privacy-store.ts");

await grantAiDataSharingConsent([
  "stt:anarlog",
  "stt:dashscope",
  "stt:openai",
  "stt:deepgram",
  "stt:google_generative_ai",
]);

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

test("a recording past Gemini Transcribe 1's speaker label limit is kept untranscribed instead of saving a truncated transcript", async (t) => {
  t.after(() => {
    fixture.files.clear();
    fixture.uploaded = [];
  });
  const attempt = async (model, seconds, header = new Uint8Array(1024)) => {
    fixture.sessionId = `gemini-${model}-${seconds}`;
    fixture.pending = true;
    fixture.audioSeconds = seconds;
    fixture.provider = {
      provider: "google_generative_ai",
      model,
      apiKey: "synthetic-key",
    };
    fixture.files.clear();
    fixture.files.set(
      `/synthetic/sessions/${fixture.sessionId}/audio.wav`,
      header,
    );
    const requests = fixture.requests;
    await transcribeSession(fixture.sessionId);
    assert.equal(fixture.playersOpened, 0);
    return fixture.requests - requests;
  };

  for (const model of ["gemini-transcribe-1", "gemini-transcribe-live-1"]) {
    assert.equal(await attempt(model, 900), 1);
    for (const seconds of [901, 0]) {
      const failures = fixture.failures.length;
      assert.equal(await attempt(model, seconds), 0);
      assert.equal(fixture.pending, true);
      assert.equal(
        getTranscriptionSetupFailure(fixture.sessionId),
        "recording_too_long_for_model",
      );
      assert.equal(fixture.failures.length, failures);
      const resolutions = fixture.resolutions;
      await retryPendingTranscriptions();
      assert.equal(fixture.resolutions, resolutions);
    }
  }
  assert.equal(await attempt("gemini-3.5-transcribe-live", 1_740), 1);

  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const recorded = new Uint8Array(44 + 3_200);
  recorded.set(wavHeader(3_200, 16_000, 1));
  assert.equal(await attempt("gemini-transcribe-1", 0, recorded), 1);
});

test("retrying a too-long recording by hand lets the new model's result decide automatic retries", async (t) => {
  const previous = fixture.provider;
  t.after(() => {
    fixture.provider = previous;
    fixture.requestError = null;
    fixture.files.clear();
    fixture.uploaded = [];
  });
  fixture.sessionId = "gemini-too-long-switched";
  fixture.pending = true;
  fixture.audioSeconds = 1_740;
  fixture.files.set(
    `/synthetic/sessions/${fixture.sessionId}/audio.wav`,
    new Uint8Array(1024),
  );
  const select = (model) => {
    fixture.provider = {
      provider: "google_generative_ai",
      model,
      apiKey: "synthetic-key",
    };
  };
  const requests = fixture.requests;

  select("gemini-transcribe-1");
  await transcribeSession(fixture.sessionId);
  await transcribeSession(fixture.sessionId);
  select("gemini-3.5-transcribe");
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requests);

  fixture.requestError = new Error("synthetic network failure");
  await transcribeSession(fixture.sessionId);
  assert.equal(fixture.requests, requests + 1);
  assert.equal(fixture.pending, true);

  fixture.requestError = null;
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requests + 2);
  assert.equal(fixture.pending, false);
});

test("a note deleted while its recording's length is being read is never uploaded", async (t) => {
  const previous = fixture.provider;
  t.after(() => {
    fixture.provider = previous;
    Object.defineProperty(fixture, "audioSeconds", {
      value: 0,
      writable: true,
    });
    fixture.files.clear();
    fixture.uploaded = [];
  });
  fixture.sessionId = "gemini-deleted-during-check";
  fixture.pending = true;
  fixture.provider = {
    provider: "google_generative_ai",
    model: "gemini-transcribe-1",
    apiKey: "synthetic-key",
  };
  fixture.files.set(
    `/synthetic/sessions/${fixture.sessionId}/audio.wav`,
    new Uint8Array(1024),
  );
  Object.defineProperty(fixture, "audioSeconds", {
    configurable: true,
    enumerable: true,
    get() {
      fixture.pending = false;
      return 600;
    },
  });
  const requests = fixture.requests;
  const failures = fixture.failures.length;

  await transcribeSession(fixture.sessionId);
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requests);
  assert.equal(fixture.failures.length, failures);
});

test("Scaleway transcripts keep estimated timings distinct from provider words", async (t) => {
  const previous = fixture.provider;
  t.after(() => {
    fixture.provider = previous;
    fixture.responseBody = null;
  });
  await grantAiDataSharingConsent(["stt:scaleway"]);
  fixture.provider = {
    provider: "scaleway",
    model: "whisper-large-v3",
    apiKey: "synthetic-key",
  };
  for (const sources of [
    ["synthetic_text"],
    ["provider_segment_interpolated", "provider_word"],
  ]) {
    fixture.pending = true;
    fixture.sessionId = `scaleway-${sources[0]}`;
    const words = sources.map((word, start) => ({
      word,
      start,
      end: start + 1,
    }));
    fixture.responseBody = JSON.stringify({
      results: { channels: [{ alternatives: [{ words }] }] },
      metadata: {
        timing_source: sources[0],
        timing_segments_by_channel:
          sources.length > 1
            ? [sources.map((source, start) => ({ start, source }))]
            : undefined,
      },
    });
    await transcribeSession(fixture.sessionId);
    const insert = fixture.transactions
      .at(-1)
      .find(({ sql }) => sql.includes("INSERT INTO transcripts"));
    assert.deepEqual(
      JSON.parse(insert.params[5]).map(
        (word) => JSON.parse(word.metadata).timing.source,
      ),
      sources,
    );
  }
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

test("hosted batch uploads mark usage data off only while it is off, and own-key uploads never use the hosted request", async (t) => {
  const { setPrivacyPreference } = await import("../settings/privacy-store.ts");
  t.after(() => setPrivacyPreference("analytics", true));
  fixture.sessionId = "usage-data";
  const transcribeWith = async (provider) => {
    fixture.provider = provider;
    fixture.pending = true;
    await transcribeSession(fixture.sessionId);
    assert.equal(fixture.pending, false);
  };
  const hosted = {
    provider: "anarlog",
    model: "cloud",
    apiKey: "synthetic-token",
  };

  await setPrivacyPreference("analytics", false);
  await transcribeWith(hosted);
  assert.equal(fixture.hostedUploads.at(-1)["x-anarlog-usage-data"], "off");

  await setPrivacyPreference("analytics", true);
  await transcribeWith(hosted);
  assert.equal(fixture.hostedUploads.length, 2);
  assert.equal(fixture.hostedUploads.at(-1)["x-anarlog-usage-data"], undefined);

  await setPrivacyPreference("analytics", false);
  await transcribeWith({
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  });
  assert.equal(fixture.hostedUploads.length, 2);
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
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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

test("silent batch continuation completes without overwriting prior transcripts while malformed responses and transport errors stay retryable", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    fixture.uploaded = [];
    fixture.responseBody = null;
    fixture.requestError = null;
    db.close();
  });
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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
  const combined = new Uint8Array(44 + 3200 + 3200);
  combined.set(wavHeader(6400, 16000, 1), 0);
  fixture.files.set(
    "/synthetic/sessions/silent-batch/audio-resume-silent.wav",
    combined,
  );
  fixture.db = db;
  fixture.uploaded = [];
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  db.exec(`
    INSERT INTO sessions (id) VALUES ('silent-batch');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES (
      'session-audio:silent-batch', 'silent-batch', 'audio-resume-silent.wav',
      'audio-resume-silent.wav', 'audio/wav', 6444, 'session_audio', 'primary',
      '{"transcript_status":"processing","capture_started_at_ms":1000}'
    );
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
      VALUES ('session-audio:silent-batch', 'silent-batch', 'audio-resume-silent.wav', 'present');
    INSERT INTO transcripts (id, session_id, source, started_at_ms, words_json)
      VALUES ('prior-edited', 'silent-batch', 'live_capture', 1000, '[{"text":"Keep me","start_ms":0,"end_ms":500}]');
    INSERT INTO app_settings (id, value_json)
      VALUES (
        'mobile_transcription_continuation:silent-batch',
        '{"filename":"audio-resume-silent.wav","offsetBytes":3244,"offsetMs":100}'
      );
  `);

  const statusOf = () =>
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE id = 'session-audio:silent-batch'",
        )
        .get().metadata_json,
    ).transcript_status;

  for (const malformed of [
    JSON.stringify({}),
    JSON.stringify({ results: {} }),
    JSON.stringify({ results: { channels: [] } }),
    JSON.stringify({ results: { channels: [{ alternatives: [] }] } }),
    JSON.stringify({ results: { channels: [{ alternatives: [{}] }] } }),
    JSON.stringify({
      results: { channels: [{ alternatives: [{ words: [] }] }] },
    }),
    JSON.stringify({
      results: {
        channels: [
          { alternatives: [{ words: [{ text: "follow up tomorrow" }] }] },
        ],
      },
    }),
    JSON.stringify({ text: "", words: [{ text: "follow up tomorrow" }] }),
  ]) {
    fixture.responseBody = malformed;
    await transcribeSession("silent-batch");
    assert.equal(statusOf(), "processing");
    assert.ok(
      db
        .prepare(
          "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:silent-batch'",
        )
        .get(),
    );
  }

  fixture.requestError = new Error("network down");
  await transcribeSession("silent-batch");
  assert.equal(statusOf(), "processing");
  fixture.requestError = null;

  const summariesBefore = fixture.summaries.length;
  fixture.responseBody = JSON.stringify({ text: "" });
  await transcribeSession("silent-batch");
  assert.equal(statusOf(), "complete");
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:silent-batch'",
      )
      .get(),
    undefined,
  );
  const rows = db
    .prepare(
      "SELECT id, words_json FROM transcripts WHERE session_id = 'silent-batch' AND deleted_at IS NULL",
    )
    .all()
    .map((row) => ({ ...row }));
  assert.deepEqual(rows, [
    {
      id: "prior-edited",
      words_json: '[{"text":"Keep me","start_ms":0,"end_ms":500}]',
    },
  ]);
  assert.equal(fixture.summaries.length, summariesBefore);

  db.exec(`
    UPDATE session_attachments
    SET metadata_json = json_set(metadata_json, '$.transcript_status', 'processing')
    WHERE id = 'session-audio:silent-batch';
    INSERT INTO app_settings (id, value_json)
      VALUES (
        'mobile_transcription_continuation:silent-batch',
        '{"filename":"audio-resume-silent.wav","offsetBytes":3244,"offsetMs":100}'
      );
  `);
  fixture.provider = {
    provider: "deepgram",
    model: "nova-3",
    apiKey: "synthetic-key",
  };
  for (const malformed of [
    JSON.stringify({ error: "unexpected" }),
    JSON.stringify({ results: { channels: [] } }),
    JSON.stringify({ results: { channels: [{ alternatives: [] }] } }),
    JSON.stringify({
      results: { channels: [{ alternatives: [{ words: [] }] }] },
    }),
    JSON.stringify({
      results: {
        channels: [
          { alternatives: [{ words: [{ text: "follow up tomorrow" }] }] },
        ],
      },
    }),
    JSON.stringify({
      results: {
        channels: [
          { alternatives: [{ transcript: "", words: [{ word: "" }] }] },
        ],
      },
    }),
  ]) {
    fixture.responseBody = malformed;
    await transcribeSession("silent-batch");
    assert.equal(statusOf(), "processing");
    assert.ok(
      db
        .prepare(
          "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:silent-batch'",
        )
        .get(),
    );
  }

  fixture.responseBody = JSON.stringify({
    results: { channels: [{ alternatives: [{ transcript: "", words: [] }] }] },
  });
  await transcribeSession("silent-batch");
  assert.equal(statusOf(), "complete");
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:silent-batch'",
      )
      .get(),
    undefined,
  );
});

test("retryPendingTranscriptions checks continuation slice size instead of combined WAV size", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const { MAX_TRANSCRIPTION_AUDIO_BYTES } =
    await import("./transcription-response.ts");
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    fixture.uploaded = [];
    fixture.responseBody = null;
    fixture.requestError = null;
    db.close();
  });
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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

  const combinedSize = MAX_TRANSCRIPTION_AUDIO_BYTES + 6400;
  const validOffsetBytes = MAX_TRANSCRIPTION_AUDIO_BYTES;
  const appendedPcm = new Uint8Array(6400).fill(5);
  const header = wavHeader(combinedSize - 44, 16000, 1);
  fixture.files.set("/synthetic/sessions/valid-slice/audio-resume-large.wav", {
    size: combinedSize,
    read(offset, length) {
      if (offset < 44) return header.slice(offset, offset + length);
      const start = Math.max(0, offset - validOffsetBytes);
      return appendedPcm.slice(start, start + length);
    },
  });
  fixture.files.set(
    "/synthetic/sessions/oversized-slice/audio-resume-huge.wav",
    {
      size: combinedSize,
      read(offset, length) {
        return offset < 44
          ? header.slice(offset, offset + length)
          : new Uint8Array(Math.min(length, combinedSize - offset));
      },
    },
  );

  fixture.db = db;
  fixture.uploaded = [];
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Auto retried slice" });

  db.exec(`
    INSERT INTO sessions (id) VALUES ('valid-slice'), ('oversized-slice'), ('oversized-full');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES
      ('session-audio:valid-slice', 'valid-slice', 'audio-resume-large.wav', 'audio-resume-large.wav', 'audio/wav', ${combinedSize}, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000}'),
      ('session-audio:oversized-slice', 'oversized-slice', 'audio-resume-huge.wav', 'audio-resume-huge.wav', 'audio/wav', ${combinedSize}, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000}'),
      ('session-audio:oversized-full', 'oversized-full', 'audio.wav', 'audio.wav', 'audio/wav', ${combinedSize}, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000}');
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability) VALUES
      ('session-audio:valid-slice', 'valid-slice', 'audio-resume-large.wav', 'present'),
      ('session-audio:oversized-slice', 'oversized-slice', 'audio-resume-huge.wav', 'present'),
      ('session-audio:oversized-full', 'oversized-full', 'audio.wav', 'present');
    INSERT INTO app_settings (id, value_json) VALUES
      ('mobile_transcription_continuation:valid-slice', '{"filename":"audio-resume-large.wav","offsetBytes":${validOffsetBytes},"offsetMs":16000000}'),
      ('mobile_transcription_continuation:oversized-slice', '{"filename":"audio-resume-huge.wav","offsetBytes":3244,"offsetMs":100}');
  `);

  await retryPendingTranscriptions();

  assert.equal(fixture.uploaded.length, 1);
  assert.equal(fixture.uploaded[0].bytes.length, 44 + appendedPcm.length);
  assert.deepEqual(fixture.uploaded[0].bytes.slice(44), appendedPcm);
  const statuses = Object.fromEntries(
    db
      .prepare(
        "SELECT session_id, json_extract(metadata_json, '$.transcript_status') AS status FROM session_attachments",
      )
      .all()
      .map((row) => [row.session_id, row.status]),
  );
  assert.deepEqual(statuses, {
    "valid-slice": "complete",
    "oversized-slice": "processing",
    "oversized-full": "processing",
  });
});

test("batch transcription and pending retries block uploads without AI consent and resume once consent is granted", async () => {
  await revokeAiDataSharingConsent();
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "consent-gated-recording";
  fixture.pending = true;
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Transcribed after consent" });
  const requestsBefore = fixture.requests;
  const failuresBefore = fixture.failures.length;

  await transcribeSession(fixture.sessionId);
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requestsBefore);
  assert.equal(fixture.failures.length, failuresBefore);
  assert.equal(fixture.pending, true);

  await grantAiDataSharingConsent(["stt:deepgram"]);
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requestsBefore);
  assert.equal(fixture.pending, true);

  await grantAiDataSharingConsent(["stt:openai"]);
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requestsBefore + 1);
  assert.equal(fixture.pending, false);
});

test("revoking AI consent during preference load or mid-upload aborts batch transcription and keeps the recording idle and retryable", async () => {
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "consent-revoked-boundary";
  fixture.pending = true;
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Recovered after re-consent" });
  await revokeAiDataSharingConsent();
  await grantAiDataSharingConsent(["stt:openai"]);

  let finishPreferences;
  fixture.preferencesWait = new Promise((resolve) => {
    finishPreferences = resolve;
  });
  const requestsBefore = fixture.requests;
  const failuresBefore = fixture.failures.length;
  const boundaryTask = transcribeSession(fixture.sessionId);
  await new Promise(setImmediate);
  await revokeAiDataSharingConsent(["stt:openai"]);
  finishPreferences();
  fixture.preferencesWait = null;
  await boundaryTask;
  assert.equal(fixture.requests, requestsBefore);
  assert.equal(fixture.failures.length, failuresBefore);
  assert.equal(fixture.pending, true);

  await grantAiDataSharingConsent(["stt:openai"]);
  let finishUpload;
  fixture.uploadWait = new Promise((resolve) => {
    finishUpload = resolve;
  });
  fixture.lastUploadSignal = null;
  const inflightTask = transcribeSession(fixture.sessionId);
  await new Promise(setImmediate);
  assert.equal(fixture.requests, requestsBefore + 1);
  assert.equal(fixture.lastUploadSignal?.aborted, false);
  await revokeAiDataSharingConsent(["stt:openai"]);
  assert.equal(fixture.lastUploadSignal?.aborted, true);
  finishUpload();
  fixture.uploadWait = null;
  await inflightTask;
  assert.equal(fixture.failures.length, failuresBefore);
  assert.equal(fixture.pending, true);

  await grantAiDataSharingConsent(["stt:openai"]);
  await retryPendingTranscriptions();
  assert.equal(fixture.requests, requestsBefore + 2);
  assert.equal(fixture.pending, false);
});

test("retryPendingTranscriptions skips local-only audio while manual transcription clears the opt-out only after STT consent and respects skip_auto_summary", async (t) => {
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
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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
  const wav = new Uint8Array(44 + 3200);
  wav.set(wavHeader(3200, 16000, 1), 0);
  fixture.files.set("/synthetic/sessions/local-only/audio.wav", wav);
  fixture.files.set("/synthetic/sessions/no-summary/audio.wav", wav);
  fixture.db = db;
  fixture.uploaded = [];
  fixture.summaries = [];
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Manual transcription" });

  db.exec(`
    INSERT INTO sessions (id) VALUES ('local-only'), ('no-summary');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES
      ('session-audio:local-only', 'local-only', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000,"skip_auto_transcription":true,"skip_auto_summary":true}'),
      ('session-audio:no-summary', 'no-summary', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":2000,"skip_auto_summary":true}');
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability) VALUES
      ('session-audio:local-only', 'local-only', 'audio.wav', 'present'),
      ('session-audio:no-summary', 'no-summary', 'audio.wav', 'present');
  `);

  const metaOf = (sessionId) =>
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE session_id = ?",
        )
        .get(sessionId).metadata_json,
    );

  await grantAiDataSharingConsent(["stt:openai"]);
  await retryPendingTranscriptions();
  assert.equal(fixture.uploaded.length, 1);
  assert.equal(
    fixture.uploaded[0].path,
    "/synthetic/sessions/no-summary/audio.wav",
  );
  assert.equal(metaOf("local-only").transcript_status, "processing");
  assert.equal(metaOf("local-only").skip_auto_transcription, true);
  assert.equal(metaOf("no-summary").transcript_status, "complete");
  assert.equal(metaOf("no-summary").skip_auto_summary, true);
  assert.deepEqual(fixture.summaries, []);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_auto_summary_pending:no-summary'",
      )
      .get(),
    undefined,
  );

  await transcribeSession("local-only", { automatic: true });
  assert.equal(fixture.uploaded.length, 1);
  assert.equal(metaOf("local-only").skip_auto_transcription, true);

  await revokeAiDataSharingConsent();
  await transcribeSession("local-only");
  assert.equal(fixture.uploaded.length, 1);
  assert.equal(metaOf("local-only").skip_auto_transcription, true);

  await grantAiDataSharingConsent(["stt:openai"]);
  await transcribeSession("local-only");
  assert.equal(fixture.uploaded.length, 2);
  assert.equal(
    fixture.uploaded[1].path,
    "/synthetic/sessions/local-only/audio.wav",
  );
  assert.equal(metaOf("local-only").transcript_status, "complete");
  assert.equal(metaOf("local-only").skip_auto_transcription, undefined);
  assert.equal(metaOf("local-only").skip_auto_summary, true);
  assert.deepEqual(fixture.summaries, []);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_auto_summary_pending:local-only'",
      )
      .get(),
    undefined,
  );
});

test("on-device transcription stores Apple's words without AI consent or a network request, and keeps background runtime until they're saved", async (t) => {
  await revokeAiDataSharingConsent();
  t.after(() => grantAiDataSharingConsent(["stt:anarlog", "stt:openai"]));
  fixture.sessionId = "on-device-recording";
  fixture.pending = true;
  fixture.provider = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
    apiKey: "",
  };
  const calls = [];
  fixture.onDevice = {
    available: true,
    transcribe: async (uri, language) => {
      calls.push({ uri, language });
      return JSON.stringify({
        locale: "en-US",
        durationSeconds: 2,
        text: "Hello there.",
        words: [
          { text: "Hello", start: 0.1, end: 0.5 },
          { text: "there.", start: 0.6, end: 1 },
        ],
      });
    },
  };
  const requests = fixture.requests;
  const failures = fixture.failures.length;

  await transcribeSession(fixture.sessionId);

  assert.equal(fixture.requests, requests);
  assert.equal(fixture.failures.length, failures);
  assert.deepEqual(calls, [
    {
      uri: "file:///synthetic/sessions/on-device-recording/audio.wav",
      language: "en",
    },
  ]);
  assert.equal(fixture.pending, false);
  const transcript = fixture.transactions
    .at(-1)
    .find(({ sql }) => sql.includes("INSERT INTO transcripts"));
  assert.equal(transcript.params[1], "apple_speech");
  assert.equal(transcript.params[2], "apple-speech");
  assert.deepEqual(
    JSON.parse(transcript.params[5]).map(({ text, start_ms, end_ms }) => ({
      text,
      start_ms,
      end_ms,
    })),
    [
      { text: "Hello", start_ms: 100, end_ms: 500 },
      { text: "there.", start_ms: 600, end_ms: 1000 },
    ],
  );
  assert.ok(fixture.summaries.includes(fixture.sessionId));
  assert.deepEqual(fixture.finishedOnDevice.at(-1), {
    job: fixture.sessionId,
    transactions: fixture.transactions.length,
  });
});

test("on-device setup failures explain themselves without error reports; an unsupported language stops automatic retries until it changes", async (t) => {
  t.after(() => {
    fixture.language = undefined;
  });
  fixture.provider = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
    apiKey: "",
  };
  const failures = fixture.failures.length;
  let attempts = 0;
  const attempt = (code) => async () => {
    attempts++;
    throw Object.assign(new Error(code), { code });
  };

  fixture.sessionId = "on-device-unsupported";
  fixture.pending = true;
  fixture.onDevice = {
    available: true,
    transcribe: attempt("on_device_language_unsupported"),
  };
  await transcribeSession(fixture.sessionId);
  assert.equal(
    getTranscriptionSetupFailure(fixture.sessionId),
    "on_device_language_unsupported",
  );
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 1);
  fixture.language = "ko";
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 2);
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 2);

  fixture.sessionId = "on-device-missing-model";
  fixture.onDevice.transcribe = attempt("on_device_assets_missing");
  await transcribeSession(fixture.sessionId);
  assert.equal(
    getTranscriptionSetupFailure(fixture.sessionId),
    "on_device_assets_missing",
  );
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 4);

  fixture.sessionId = "on-device-unavailable";
  fixture.onDevice.available = false;
  await transcribeSession(fixture.sessionId);
  assert.equal(
    getTranscriptionSetupFailure(fixture.sessionId),
    "on_device_unavailable",
  );
  assert.equal(attempts, 4);
  assert.equal(fixture.pending, true);
  assert.equal(fixture.failures.length, failures);
});

test("an on-device run stopped in the background resumes on the next pass, which runs only for the on-device provider", async () => {
  fixture.sessionId = "on-device-interrupted";
  fixture.pending = true;
  fixture.provider = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
    apiKey: "",
  };
  const failures = fixture.failures.length;
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      if (attempts === 1)
        throw Object.assign(new Error("Stopped"), {
          code: "on_device_cancelled",
        });
      return JSON.stringify({
        locale: "en-US",
        durationSeconds: 1,
        text: "Resumed",
        words: [{ text: "Resumed", start: 0, end: 0.4 }],
      });
    },
  };
  await transcribeSession(fixture.sessionId, { automatic: true });
  assert.equal(getTranscriptionSetupFailure(fixture.sessionId), null);
  assert.equal(fixture.pending, true);
  assert.equal(fixture.failures.length, failures);

  const provider = fixture.provider;
  fixture.provider = { provider: "openai", model: "whisper-1", apiKey: "k" };
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 1);

  fixture.provider = provider;
  await retryPendingOnDeviceTranscriptions();
  assert.equal(attempts, 2);
  assert.equal(fixture.pending, false);
});

const onDeviceProvider = {
  provider: "apple_speech",
  baseUrl: "",
  model: "apple-speech",
  apiKey: "",
};
const onDeviceResult = (text) =>
  JSON.stringify({
    locale: "en-US",
    durationSeconds: 1,
    text,
    words: [{ text, start: 0, end: 0.4 }],
  });

test("a retry requested while a pass runs scans again once that pass settles", async () => {
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "on-device-stopped-mid-pass";
  fixture.pending = true;
  fixture.provider = onDeviceProvider;
  let stop;
  const stopped = new Promise((resolve) => {
    stop = resolve;
  });
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      if (attempts > 1) return onDeviceResult("Resumed");
      await stopped;
      throw Object.assign(new Error("Stopped"), {
        code: "on_device_cancelled",
      });
    },
  };

  const pass = retryPendingTranscriptions();
  for (let tick = 0; attempts === 0 && tick < 100; tick++)
    await new Promise(setImmediate);
  assert.equal(attempts, 1);
  const requested = retryPendingTranscriptions();
  stop();
  await Promise.all([pass, requested]);

  assert.equal(attempts, 2);
  assert.equal(fixture.pending, false);
});

test("an on-device run stopped in the background isn't restarted by a pass queued before the stop, and resumes in the foreground", async (t) => {
  t.after(() => {
    fixture.appState = "active";
  });
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "on-device-cancelled-from-live-activity";
  fixture.pending = true;
  fixture.provider = onDeviceProvider;
  let stop;
  const stopped = new Promise((resolve) => {
    stop = resolve;
  });
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      if (attempts > 1) return onDeviceResult("Resumed");
      await stopped;
      throw Object.assign(new Error("Stopped"), {
        code: "on_device_cancelled",
      });
    },
  };

  const pass = retryPendingTranscriptions();
  for (let tick = 0; attempts === 0 && tick < 100; tick++)
    await new Promise(setImmediate);
  const queued = retryPendingTranscriptions();
  fixture.appState = "background";
  stop();
  await Promise.all([pass, queued]);
  assert.equal(attempts, 1);
  assert.equal(fixture.pending, true);

  fixture.appState = "active";
  await retryPendingTranscriptions();
  assert.equal(attempts, 2);
  assert.equal(fixture.pending, false);
});

test("a retry pass waits for a run already in flight and resumes the recording if that run stopped", async () => {
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "on-device-settling-during-pass";
  fixture.pending = true;
  fixture.provider = onDeviceProvider;
  let stop;
  const stopped = new Promise((resolve) => {
    stop = resolve;
  });
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      if (attempts > 1) return onDeviceResult("Resumed");
      await stopped;
      throw Object.assign(new Error("Stopped"), {
        code: "on_device_cancelled",
      });
    },
  };

  const run = transcribeSession(fixture.sessionId);
  for (let tick = 0; attempts === 0 && tick < 100; tick++)
    await new Promise(setImmediate);
  const pass = retryPendingTranscriptions();
  for (let tick = 0; tick < 3; tick++) await new Promise(setImmediate);
  stop();
  await Promise.all([run, pass]);

  assert.equal(attempts, 2);
  assert.equal(fixture.pending, false);
});

test("an automatic run of a stopped recording doesn't start while the app is in the background", async (t) => {
  t.after(() => {
    fixture.appState = "active";
  });
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "on-device-stopped-then-queued";
  fixture.pending = true;
  fixture.provider = onDeviceProvider;
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      if (attempts > 1) return onDeviceResult("Resumed");
      throw Object.assign(new Error("Stopped"), {
        code: "on_device_cancelled",
      });
    },
  };
  await transcribeSession(fixture.sessionId, { automatic: true });

  fixture.appState = "background";
  await transcribeSession(fixture.sessionId, { automatic: true });
  assert.equal(attempts, 1);
  assert.equal(fixture.pending, true);

  fixture.appState = "active";
  await transcribeSession(fixture.sessionId, { automatic: true });
  assert.equal(attempts, 2);
  assert.equal(fixture.pending, false);
});

test("an on-device language block no longer holds back automatic retries once a cloud provider is chosen", async () => {
  await grantAiDataSharingConsent(["stt:openai"]);
  fixture.db = null;
  fixture.files.clear();
  fixture.sessionId = "on-device-language-then-cloud";
  fixture.pending = true;
  fixture.provider = onDeviceProvider;
  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      throw Object.assign(new Error("Unsupported"), {
        code: "on_device_language_unsupported",
      });
    },
  };
  await transcribeSession(fixture.sessionId);
  await retryPendingTranscriptions();
  assert.equal(attempts, 1);

  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Transcribed in the cloud" });
  const requests = fixture.requests;
  await retryPendingTranscriptions();

  assert.equal(fixture.requests, requests + 1);
  assert.equal(fixture.pending, false);
});

test("a retry pass works through the whole backlog, and blocked recordings don't hold back the ones behind them", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    db.close();
  });
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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
  const wav = new Uint8Array(44 + 3200);
  wav.set(wavHeader(3200, 16000, 1), 0);
  const addRecordings = (ids) => {
    for (const id of ids)
      fixture.files.set(`/synthetic/sessions/${id}/audio.wav`, wav);
    const values = (row) => ids.map(row).join(", ");
    db.exec(`
      INSERT INTO sessions (id) VALUES ${values((id) => `('${id}')`)};
      INSERT INTO session_attachments (
        id, session_id, filename, relative_path, content_type, size_bytes,
        source_type, source_id, metadata_json
      ) VALUES ${values((id) => `('session-audio:${id}', '${id}', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000}')`)};
      INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
      VALUES ${values((id) => `('session-audio:${id}', '${id}', 'audio.wav', 'present')`)};
    `);
  };
  const backlog = (from, to) =>
    Array.from(
      { length: to - from },
      (_, index) => `backlog-${String(from + index).padStart(2, "0")}`,
    );
  const completed = () =>
    db
      .prepare(
        "SELECT session_id FROM session_attachments WHERE json_extract(metadata_json, '$.transcript_status') = 'complete' ORDER BY session_id",
      )
      .all()
      .map((row) => row.session_id);
  fixture.db = db;
  fixture.provider = onDeviceProvider;
  const blocked = new Set(backlog(0, 8));
  fixture.onDevice = {
    available: true,
    transcribe: async (uri) => {
      if ([...blocked].some((id) => uri.includes(`/${id}/`)))
        throw Object.assign(new Error("Unsupported"), {
          code: "on_device_language_unsupported",
        });
      return onDeviceResult("Transcribed");
    },
  };

  addRecordings(backlog(0, 10));
  await retryPendingTranscriptions();
  assert.deepEqual(completed(), backlog(8, 10));

  addRecordings(backlog(10, 12));
  await retryPendingTranscriptions();
  assert.deepEqual(completed(), backlog(8, 12));
});

async function catalogDatabase() {
  const db = new DatabaseSync(":memory:");
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717120000_e2ee_replica.sql",
    "20260717140000_attachment_local_state.sql",
    "20260717170000_attachment_cloud_sync_intent.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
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
  return db;
}

test("audio a desktop recorded without transcription is left to that desktop, while other recordings transcribe", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const db = await catalogDatabase();
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    fixture.uploaded = [];
    fixture.responseBody = null;
    db.close();
  });
  const wav = new Uint8Array(44 + 3200);
  wav.set(wavHeader(3200, 16000, 1), 0);
  fixture.files.set("/synthetic/sessions/desktop-audio-only/audio.wav", wav);
  fixture.files.set("/synthetic/sessions/phone-recording/audio.wav", wav);
  fixture.db = db;
  fixture.uploaded = [];
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Phone transcript" });
  await grantAiDataSharingConsent(["stt:openai"]);
  db.exec(`
    INSERT INTO sessions (id) VALUES ('desktop-audio-only'), ('phone-recording');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES
      ('session-audio:desktop-audio-only', 'desktop-audio-only', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000,"untranscribed_audio":true}'),
      ('session-audio:phone-recording', 'phone-recording', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":2000}');
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability) VALUES
      ('session-audio:desktop-audio-only', 'desktop-audio-only', 'audio.wav', 'present'),
      ('session-audio:phone-recording', 'phone-recording', 'audio.wav', 'present');
  `);
  const metaOf = (sessionId) =>
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE session_id = ?",
        )
        .get(sessionId).metadata_json,
    );

  await retryPendingTranscriptions();
  await retryPendingTranscriptions();
  await transcribeSession("desktop-audio-only");

  assert.deepEqual(
    fixture.uploaded.map(({ path }) => path),
    ["/synthetic/sessions/phone-recording/audio.wav"],
  );
  assert.equal(metaOf("phone-recording").transcript_status, "complete");
  assert.deepEqual(metaOf("desktop-audio-only"), {
    transcript_status: "processing",
    capture_started_at_ms: 1000,
    untranscribed_audio: true,
  });
});

test("a phone transcript writes nothing once a desktop flags the audio as recorded without transcription", async (t) => {
  const { wavHeader } = await import("../audio/pcm-wav.ts");
  const db = await catalogDatabase();
  t.after(() => {
    fixture.db = null;
    fixture.files.clear();
    fixture.uploaded = [];
    fixture.responseBody = null;
    fixture.uploadWait = null;
    fixture.failures = [];
    db.close();
  });
  const wav = new Uint8Array(44 + 3200);
  wav.set(wavHeader(3200, 16000, 1), 0);
  fixture.files.set("/synthetic/sessions/appended/audio.wav", wav);
  fixture.summaries = [];
  fixture.failures = [];
  fixture.db = db;
  fixture.provider = {
    provider: "openai",
    model: "whisper-1",
    apiKey: "synthetic-key",
  };
  fixture.responseBody = JSON.stringify({ text: "Phone audio" });
  await grantAiDataSharingConsent(["stt:openai"]);
  db.exec(`
    INSERT INTO sessions (id) VALUES ('appended');
    INSERT INTO session_attachments (
      id, session_id, filename, relative_path, content_type, size_bytes,
      source_type, source_id, metadata_json
    ) VALUES ('session-audio:appended', 'appended', 'audio.wav', 'audio.wav', 'audio/wav', 3244, 'session_audio', 'primary', '{"transcript_status":"processing","capture_started_at_ms":1000}');
    INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability)
      VALUES ('session-audio:appended', 'appended', 'audio.wav', 'present');
  `);
  let release;
  fixture.uploadWait = new Promise((resolve) => (release = resolve));

  const requests = fixture.requests;
  const run = transcribeSession("appended");
  for (let tick = 0; fixture.requests === requests && tick < 100; tick++)
    await new Promise(setImmediate);
  assert.equal(fixture.requests, requests + 1);
  db.exec(`UPDATE session_attachments
    SET metadata_json = json_set(metadata_json, '$.untranscribed_audio', json('true'))
    WHERE id = 'session-audio:appended';
    INSERT INTO transcripts (id, session_id, words_json, started_at_ms)
      VALUES ('desktop', 'appended', '[{"text":"Desktop"}]', 1000);`);
  release();
  await run;

  assert.deepEqual(
    db
      .prepare(
        "SELECT id FROM transcripts WHERE session_id = 'appended' AND deleted_at IS NULL",
      )
      .all()
      .map(({ id }) => id),
    ["desktop"],
  );
  assert.deepEqual(fixture.summaries, []);
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_auto_summary_pending:appended'",
      )
      .get(),
    undefined,
  );
  assert.deepEqual(fixture.failures, []);

  assert.deepEqual(
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE id = 'session-audio:appended'",
        )
        .get().metadata_json,
    ),
    {
      transcript_status: "processing",
      capture_started_at_ms: 1000,
      untranscribed_audio: true,
    },
  );
});

test("a transcription job keeps its retry blocks across failed runs and evictions until a run completes", async () => {
  const { nextTranscriptionJob } = await import("./transcribe.ts");
  const task = Promise.resolve();
  const running = { status: { state: "running" }, task };
  const failed = (setupFailure = null) => ({
    status: { state: "failed", setupFailure },
  });
  for (const [name, from, event, expected] of [
    ["admission starts a run", undefined, { type: "admitted", task }, running],
    [
      "admission keeps blocks from earlier runs",
      { ...failed("on_device_assets_missing"), languageBlock: "ko" },
      { type: "admitted", task },
      { ...running, languageBlock: "ko" },
    ],
    [
      "a skipped run returns to idle until it settles",
      { ...running, stoppedOnDevice: true },
      { type: "cleared" },
      { status: { state: "idle" }, task, stoppedOnDevice: true },
    ],
    [
      "a completed run clears every block",
      {
        ...running,
        retryBlocked: true,
        stoppedOnDevice: true,
        languageBlock: "ko",
      },
      { type: "completed" },
      { status: { state: "idle" }, task },
    ],
    [
      "an unsupported language blocks that language",
      running,
      { type: "language_unsupported", language: "ko" },
      { ...running, languageBlock: "ko" },
    ],
    [
      "a full queue fails without blocking automatic retries",
      undefined,
      { type: "failed", code: "stt_admission_full" },
      { ...failed(), retryBlocked: false, stoppedOnDevice: false },
    ],
    [
      "a temporary failure stays retryable",
      running,
      { type: "failed", code: "stt_http_error" },
      { ...failed(), task, retryBlocked: false, stoppedOnDevice: false },
    ],
    [
      "a permanent failure blocks automatic retries",
      running,
      { type: "failed", code: "stt_live_only" },
      { ...failed(), task, retryBlocked: true, stoppedOnDevice: false },
    ],
    [
      "a permanent setup failure explains itself and blocks automatic retries",
      running,
      { type: "failed", code: "on_device_unavailable" },
      {
        ...failed("on_device_unavailable"),
        task,
        retryBlocked: true,
        stoppedOnDevice: false,
      },
    ],
    [
      "a temporary setup failure explains itself and keeps an earlier stop",
      { ...running, stoppedOnDevice: true },
      { type: "failed", code: "on_device_language_unsupported" },
      {
        ...failed("on_device_language_unsupported"),
        task,
        retryBlocked: false,
        stoppedOnDevice: true,
      },
    ],
    [
      "a stopped on-device run waits for the foreground",
      running,
      { type: "failed", code: "on_device_cancelled" },
      { ...failed(), task, retryBlocked: false, stoppedOnDevice: true },
    ],
    [
      "a later temporary failure keeps an earlier block",
      { ...running, retryBlocked: true },
      { type: "failed", code: "stt_http_error" },
      { ...failed(), task, retryBlocked: true, stoppedOnDevice: false },
    ],
    [
      "a settled run keeps its failure and blocks",
      { ...failed(), task, retryBlocked: true },
      { type: "settled" },
      { ...failed(), task: undefined, retryBlocked: true },
    ],
    [
      "a settled idle run is forgotten",
      { status: { state: "idle" }, task },
      { type: "settled" },
      null,
    ],
    ["an evicted failure is forgotten", failed(), { type: "cleared" }, null],
    [
      "an evicted failure keeps its blocks",
      { ...failed("on_device_language_unsupported"), languageBlock: "ko" },
      { type: "cleared" },
      { status: { state: "idle" }, languageBlock: "ko" },
    ],
  ]) {
    assert.deepEqual(nextTranscriptionJob(from, event), expected, name);
  }
});

test("failures past the 100 kept are evicted oldest first, keep their retry blocks, and a recording that failed again keeps its place", async (t) => {
  const previous = fixture.onDevice;
  t.after(() => {
    fixture.onDevice = previous;
  });
  fixture.db = null;
  fixture.files.clear();
  fixture.provider = onDeviceProvider;
  fixture.onDevice = { available: false };
  const fail = async (sessionId) => {
    fixture.sessionId = sessionId;
    fixture.pending = true;
    await transcribeSession(sessionId);
  };
  await fail("evicted-blocked");
  await fail("failed-again");
  for (let index = 0; index < 98; index++) await fail(`kept-${index}`);
  await fail("failed-again");
  await fail("newer-1");
  await fail("newer-2");

  assert.equal(getTranscriptionSetupFailure("evicted-blocked"), null);
  assert.equal(getTranscriptionSetupFailure("kept-0"), null);
  assert.equal(
    getTranscriptionSetupFailure("failed-again"),
    "on_device_unavailable",
  );
  assert.equal(getTranscriptionSetupFailure("kept-1"), "on_device_unavailable");

  let attempts = 0;
  fixture.onDevice = {
    available: true,
    transcribe: async () => {
      attempts++;
      return onDeviceResult("Retried");
    },
  };
  fixture.sessionId = "evicted-blocked";
  fixture.pending = true;
  await retryPendingTranscriptions();
  assert.equal(attempts, 0);
  assert.equal(fixture.pending, true);
});
