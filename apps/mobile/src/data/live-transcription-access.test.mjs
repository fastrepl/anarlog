import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { beforeEach, test } from "node:test";

const root = new URL("../", import.meta.url);
const fixture = (globalThis.liveAccessFixture = {
  session: null,
  listeners: new Set(),
  sockets: [],
  failures: [],
  provider: null,
  native: [],
  transactions: [],
  apiKey: "synthetic-key",
  storage: new Map(),
});
const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.liveAccessFixture;
    export default {
      getItem: async (key) => f.storage.get(key) ?? null,
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@anlg/mobile-bridge": `export async function startProviderLiveTranscription(json, listener, options) {
    const f = globalThis.liveAccessFixture;
    let resolveFinish = null;
    const native = {request: JSON.parse(json), listener, signal: options.signal, sent: [], cancelled: false,
      sendAudio(data) { if (f.backpressure) throw new Error('queue full'); this.sent.push(data); },
      async finish() {
        if (f.finalizeWait) {
          const completed = await new Promise((resolve) => {
            resolveFinish = resolve;
            f.finalizeWait.then((result) => resolve(result));
          });
          resolveFinish = null;
          if (completed) f.finalize?.(listener);
          return completed;
        }
        f.finalize?.(listener);
        return !f.finalizeFailed;
      },
      cancel() {
        this.cancelled = true;
        resolveFinish?.(false);
      },
    };
    f.native.push(native);
    if (f.connectWait) await f.connectWait;
    return native;
  }`,
  "react-native": `export const Platform = { OS: "ios" };`,
  "@/auth/client": `const f = globalThis.liveAccessFixture; export const supabase = { auth: {
    getSession: async () => ({ data: { session: f.session } }),
    onAuthStateChange: listener => { f.listeners.add(listener); return { data: { subscription: { unsubscribe: () => f.listeners.delete(listener) } } }; }
  } };`,
  "@/db": `export async function execute() { return []; } export async function executeTransaction(statements) { const f = globalThis.liveAccessFixture; f.transactions.push(statements); return statements.map(({sql, params}) => f.db ? f.db.prepare(sql).run(...params).changes : 1); }`,
  "@/settings/providers": `export async function readProviderConfig() { globalThis.liveAccessFixture.providerRead?.(); return globalThis.liveAccessFixture.provider ?? { provider: 'anarlog', model: 'cloud' }; } export async function readProviderKey() { return globalThis.liveAccessFixture.apiKey; }`,
  "@/settings/preferences": `export async function readPreferences() { return { ai_language: "en", spoken_languages: ["ko"], personalization_dictionary_terms: ["Anarlog"] }; }`,
  "@/settings/preferences-model": `export const applyTranscriptionPreferences = url => url;`,
  "@/lib/ids": `export const id = () => 'transcript-test'; export const nowIso = () => new Date().toISOString();`,
  "@/lib/env": `export const env = { apiUrl: 'https://api.anarlog.test' };`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError(error) { globalThis.liveAccessFixture.failures.push(error); }`,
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

const { SessionLiveTranscription, markSessionAudioTranscribed } =
  await import("./live-transcription.ts");
const { grantAiDataSharingConsent, revokeAiDataSharingConsent } =
  await import("../settings/privacy-store.ts");

function session(claims) {
  return {
    user: { id: "account-a" },
    access_token: `test.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.signature`,
  };
}
function emitAuth(next) {
  fixture.session = next;
  for (const listener of fixture.listeners) listener("TOKEN_REFRESHED", next);
}
const settle = () => new Promise(setImmediate);

beforeEach(async () => {
  fixture.db = null;
  fixture.session = null;
  fixture.listeners.clear();
  fixture.sockets = [];
  fixture.failures = [];
  fixture.provider = null;
  fixture.providerRead = null;
  fixture.apiKey = "synthetic-key";
  fixture.native = [];
  fixture.transactions = [];
  fixture.backpressure = false;
  fixture.finalizeFailed = false;
  fixture.finalize = null;
  fixture.finalizeWait = null;
  fixture.connectWait = null;
  await revokeAiDataSharingConsent();
  await grantAiDataSharingConsent(["stt:anarlog", "stt:assemblyai"]);
  globalThis.WebSocket = class {
    static OPEN = 1;
    readyState = 0;
    bufferedAmount = 0;
    sent = [];
    constructor(_url, _protocols, options) {
      this.headers = options?.headers;
      fixture.sockets.push(this);
    }
    open() {
      this.readyState = 1;
      this.onopen?.();
    }
    send(data) {
      this.sent.push(data);
    }
    close() {
      this.readyState = 3;
      this.onclose?.();
    }
  };
});

test("free and expired accounts record locally without opening a hosted socket or reporting a failure", async () => {
  for (const claims of [
    {},
    {
      subscription_status: "trialing",
      trial_end: Date.now() / 1000 - 1,
      entitlements: ["hyprnote_pro"],
    },
  ]) {
    fixture.session = session(claims);
    const updates = [];
    const live = new SessionLiveTranscription("note-a", 16000, 1, (update) =>
      updates.push(update),
    );
    await settle();
    live.sendAudio(new ArrayBuffer(16));
    assert.equal(updates.at(-1).status, "fallback");
    assert.equal(await live.stop(), false);
  }
  assert.equal(fixture.sockets.length, 0);
  assert.equal(fixture.failures.length, 0);
});

test("trial expiry closes an active socket and stops sending audio while preserving local recording", async (t) => {
  const now = Date.UTC(2026, 8, 6);
  t.mock.timers.enable({ apis: ["Date", "setTimeout", "setInterval"], now });
  fixture.session = session({
    subscription_status: "trialing",
    trial_end: (now + 2000) / 1000,
  });
  const updates = [];
  const live = new SessionLiveTranscription("note-a", 16000, 1, (update) =>
    updates.push(update),
  );
  await settle();
  const socket = fixture.sockets[0];
  socket.open();
  live.sendAudio(new ArrayBuffer(16));
  assert.equal(updates.at(-1).status, "live");
  t.mock.timers.tick(2000);
  live.sendAudio(new ArrayBuffer(16));
  assert.equal(socket.readyState, 3);
  assert.equal(socket.sent.length, 1);
  assert.equal(updates.at(-1).status, "fallback");
  assert.equal(fixture.listeners.size, 0);
  assert.equal(fixture.failures.length, 0);
  assert.equal(await live.stop(), false);
});

test("renewal during recording clears the trial deadline; sign-out still closes the connection", async (t) => {
  const now = Date.UTC(2026, 8, 6);
  t.mock.timers.enable({ apis: ["Date", "setTimeout", "setInterval"], now });
  fixture.session = session({
    subscription_status: "trialing",
    trial_end: (now + 2000) / 1000,
  });
  const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
  await settle();
  const socket = fixture.sockets[0];
  socket.open();
  emitAuth(
    session({ subscription_status: "active", entitlements: ["hyprnote_pro"] }),
  );
  t.mock.timers.tick(2000);
  live.sendAudio(new ArrayBuffer(16));
  assert.equal(socket.readyState, 1);
  assert.equal(socket.sent.length, 1);
  emitAuth(null);
  assert.equal(socket.readyState, 3);
  await live.stop();
  assert.equal(fixture.listeners.size, 0);
});

function providerSession(model = "universal-3-5-pro-realtime") {
  fixture.provider = {
    provider: "assemblyai",
    model,
    baseUrl: "https://api.assemblyai.com",
  };
  fixture.session = session({
    subscription_status: "trialing",
    trial_end: Date.now() / 1000 - 100,
  });
}
function transcript(text = "Hello", isFinal = true) {
  return JSON.stringify({
    type: "Results",
    is_final: isFinal,
    start: 0,
    duration: 1,
    channel_index: [0],
    channel: {
      alternatives: [
        {
          transcript: text,
          words: [{ word: text, start: 0, end: 1, speaker: 1 }],
        },
      ],
    },
  });
}

test("own-key live recording works after trial expiry and persists the selected provider and final words", async () => {
  providerSession();
  const updates = [];
  const live = new SessionLiveTranscription("note-a", 16000, 1, (update) =>
    updates.push(update),
  );
  const pcm = new ArrayBuffer(6400);
  live.sendAudio(pcm);
  await settle();
  const native = fixture.native[0];
  assert.equal(fixture.sockets.length, 0);
  assert.equal(native.request.provider, "assemblyai");
  assert.equal(native.request.api_key, "synthetic-key");
  assert.deepEqual(native.request.params, {
    model: "universal-3-5-pro-realtime",
    sample_rate: 16000,
    channels: 1,
    languages: ["en", "ko"],
    keywords: ["Anarlog"],
  });
  assert.deepEqual(native.sent, [pcm]);
  native.listener.onMessage(transcript("Hel", false));
  assert.equal(updates.at(-1).text, "Hel");
  assert.equal(fixture.transactions.length, 0);
  native.listener.onMessage(transcript("Hello"));
  await settle();
  assert.equal(
    updates.at(-1).text,
    "",
    "Committed words are read from SQLite, not repeated as a partial",
  );
  fixture.finalize = (listener) => listener.onMessage(transcript("Hello!"));
  assert.equal(await live.stop(), true);
  assert.equal(native.cancelled, true);
  const insert = fixture.transactions[0][1];
  assert.deepEqual(insert.params.slice(1, 3), [
    "assemblyai",
    "universal-3-5-pro-realtime",
  ]);
  const finish = fixture.transactions.at(-1)[0];
  assert.equal(JSON.parse(finish.params[0])[0].text, "Hello!");
  assert.equal(
    JSON.parse(JSON.parse(finish.params[1])[0].value).provider,
    "assemblyai",
  );
  assert.equal(fixture.failures.length, 0);
});

test("hosted live handshakes mark usage data off only while it is off, and own-key streams never carry it", async (t) => {
  const { setPrivacyPreference } = await import("../settings/privacy-store.ts");
  t.after(() => setPrivacyPreference("analytics", true));
  const hostedUsageHeader = async () => {
    const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
    await settle();
    await live.stop();
    return fixture.sockets.at(-1).headers["x-anarlog-usage-data"];
  };
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });

  await setPrivacyPreference("analytics", false);
  assert.equal(await hostedUsageHeader(), "off");
  await setPrivacyPreference("analytics", true);
  assert.equal(await hostedUsageHeader(), undefined);
  assert.equal(fixture.sockets.length, 2);

  await setPrivacyPreference("analytics", false);
  providerSession();
  const byok = new SessionLiveTranscription("note-a", 16000, 1, () => {});
  await settle();
  assert.equal(fixture.sockets.length, 2);
  assert.doesNotMatch(
    JSON.stringify(fixture.native[0].request),
    /x-anarlog-usage-data/,
  );
  await byok.stop();
});

test("batch models and missing keys keep local recording without attempting a live connection", async () => {
  for (const [model, apiKey] of [
    ["universal-3-5-pro", "synthetic-key"],
    ["universal-3-5-pro-realtime", ""],
  ]) {
    providerSession(model);
    fixture.apiKey = apiKey;
    const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
    await settle();
    assert.equal(await live.stop(), false);
  }
  assert.equal(fixture.native.length, 0);
  assert.equal(fixture.failures.length, 0);
});

test("on-device transcription records locally, even for Pro, and leaves the audio for transcription after Stop", async () => {
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  fixture.provider = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
  };
  const updates = [];
  const live = new SessionLiveTranscription("note-a", 16000, 1, (update) =>
    updates.push(update),
  );
  await settle();
  live.sendAudio(new ArrayBuffer(16));
  assert.equal(updates.at(-1).status, "fallback");
  assert.equal(await live.stop(), false);
  assert.equal(fixture.sockets.length, 0);
  assert.equal(fixture.native.length, 0);
  assert.equal(fixture.failures.length, 0);
});

test("a full connect backlog of unaligned frames fits the native audio queue without losing PCM", async (t) => {
  providerSession();
  let connected;
  fixture.connectWait = new Promise((resolve) => {
    connected = resolve;
  });
  const updates = [];
  const live = new SessionLiveTranscription("note-a", 16000, 1, (update) =>
    updates.push(update),
  );
  t.after(() => live.stop());
  await settle();
  const native = fixture.native[0];
  const chunks = [];
  t.mock.method(native, "sendAudio", (buffer) => {
    for (let offset = 0; offset < buffer.byteLength; offset += 3200) {
      if (chunks.length === 100) throw new Error("queue full");
      chunks.push(Buffer.from(buffer.slice(offset, offset + 3200)));
    }
  });
  const pcm = Uint8Array.from({ length: 320_000 }, (_, i) => i % 251);
  for (let offset = 0; offset < pcm.byteLength; offset += 4096) {
    live.sendAudio(pcm.slice(offset, offset + 4096).buffer);
  }
  assert.equal(chunks.length, 0);

  connected();
  await settle();
  assert.equal(updates.at(-1).status, "live");
  assert.equal(native.cancelled, false);
  assert.equal(chunks.length, 100);
  assert.deepEqual(Buffer.concat(chunks), Buffer.from(pcm));
  assert.equal(fixture.failures.length, 0);
  native.listener.onMessage(transcript());
  assert.equal(await live.stop(), true);
});

test("sign-out cancels an own-key stream and ignores late provider callbacks", async () => {
  providerSession();
  const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
  await settle();
  const native = fixture.native[0];
  emitAuth(null);
  live.sendAudio(new ArrayBuffer(16));
  native.listener.onMessage(transcript());
  await settle();
  assert.equal(native.cancelled, true);
  assert.equal(native.sent.length, 0);
  assert.equal(fixture.transactions.length, 0);
  assert.equal(await live.stop(), false);
});

test("stopping while an own-key connection is pending cancels it without uploading queued audio", async () => {
  providerSession();
  let connected;
  fixture.connectWait = new Promise((resolve) => {
    connected = resolve;
  });
  const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
  live.sendAudio(new ArrayBuffer(16));
  await settle();
  const stop = live.stop();
  connected();
  assert.equal(await stop, false);
  assert.equal(fixture.native[0].signal.aborted, true);
  assert.equal(fixture.native[0].cancelled, true);
  assert.equal(fixture.native[0].sent.length, 0);
});

test("provider failure, backpressure, and incomplete finalization leave the recording for batch recovery", async () => {
  for (const failure of ["provider", "backpressure", "finalize"]) {
    providerSession();
    const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
    await settle();
    const native = fixture.native.at(-1);
    if (failure === "provider") native.listener.onError();
    if (failure === "backpressure") {
      fixture.backpressure = true;
      live.sendAudio(new ArrayBuffer(16));
    }
    if (failure === "finalize") {
      native.listener.onMessage(transcript());
      fixture.finalizeFailed = true;
    }
    assert.equal(await live.stop(), false);
    assert.equal(native.cancelled, true);
    fixture.backpressure = false;
  }
});

test("an account change during settings reads cannot start a connection with the previous account's key", async () => {
  providerSession();
  fixture.providerRead = () => {
    fixture.session = null;
  };
  const live = new SessionLiveTranscription("note-a", 16000, 1, () => {});
  await settle();
  assert.equal(fixture.native.length, 0);
  assert.equal(await live.stop(), false);
  assert.equal(fixture.listeners.size, 0);
});

test("resumed live transcription retains earlier words and aligns new words with the appended audio", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    db.close();
  });
  for (const migration of [
    "20260710223922_canonical_data_model.sql",
    "20260815100000_transcript_content_revision.sql",
    "20260815100100_transcript_live_deltas.sql",
  ]) {
    db.exec(
      readFileSync(
        new URL(
          `../../../../crates/db-app/migrations/${migration}`,
          import.meta.url,
        ),
        "utf8",
      ),
    );
  }
  db.exec(`INSERT INTO sessions (id) VALUES ('note-a');
    INSERT INTO transcripts (id, session_id, words_json, started_at_ms) VALUES ('earlier', 'note-a', '[{"text":"Original"}]', 1000);`);
  fixture.db = db;
  providerSession();
  const live = new SessionLiveTranscription("note-a", 16000, 1, () => {}, {
    startedAtMs: 6000,
    resuming: true,
  });
  await settle();
  fixture.native[0].listener.onMessage(transcript("Continued"));
  assert.equal(await live.stop(), true);
  const rows = db
    .prepare(
      "SELECT id, words_json, started_at_ms, ended_at_ms FROM transcripts WHERE deleted_at IS NULL ORDER BY started_at_ms",
    )
    .all();
  assert.equal(rows.length, 2);
  assert.equal(JSON.parse(rows[0].words_json)[0].text, "Original");
  assert.equal(JSON.parse(rows[1].words_json)[0].text, "Continued");
  assert.equal(rows[1].started_at_ms, 6000);
  assert.equal(
    rows[1].ended_at_ms,
    6000 + JSON.parse(rows[1].words_json)[0].end_ms,
  );
});

test("a cleanly finalized silent resumed live stream completes without replacing prior edits or requiring batch fallback", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    db.close();
  });
  for (const migration of [
    "20260710223922_canonical_data_model.sql",
    "20260815100000_transcript_content_revision.sql",
    "20260815100100_transcript_live_deltas.sql",
  ]) {
    db.exec(
      readFileSync(
        new URL(
          `../../../../crates/db-app/migrations/${migration}`,
          import.meta.url,
        ),
        "utf8",
      ),
    );
  }
  db.exec(`INSERT INTO sessions (id) VALUES ('note-a');
    INSERT INTO session_attachments (id, session_id, source_type, source_id, metadata_json)
      VALUES ('session-audio:note-a', 'note-a', 'session_audio', 'primary', '{"transcript_status":"processing"}');
    INSERT INTO app_settings (id, value_json)
      VALUES ('mobile_transcription_continuation:note-a', '{"filename":"audio-resume-1.wav","offsetBytes":3244,"offsetMs":100}');
    INSERT INTO transcripts (id, session_id, words_json, started_at_ms)
      VALUES ('edited', 'note-a', '[{"text":"Corrected"}]', 1000);`);
  fixture.db = db;

  providerSession();
  const nativeLive = new SessionLiveTranscription(
    "note-a",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-native" },
  );
  await settle();
  nativeLive.sendAudio(new ArrayBuffer(3200));
  assert.equal(await nativeLive.stop(), true);
  assert.equal(nativeLive.hasWords, false);
  assert.equal(nativeLive.transcriptId, "cont-native");

  fixture.finalizeFailed = true;
  const failedLive = new SessionLiveTranscription(
    "note-a",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-failed" },
  );
  await settle();
  assert.equal(await failedLive.stop(), false);
  fixture.finalizeFailed = false;

  fixture.provider = null;
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const hostedLive = new SessionLiveTranscription(
    "note-a",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-hosted" },
  );
  await settle();
  const socket = fixture.sockets.at(-1);
  socket.open();
  hostedLive.sendAudio(new ArrayBuffer(3200));
  const stopPromise = hostedLive.stop();
  await settle();
  socket.onmessage?.({ data: JSON.stringify({ type: "Metadata" }) });
  assert.equal(await stopPromise, true);
  assert.equal(hostedLive.hasWords, false);

  await markSessionAudioTranscribed("note-a", { scheduleSummary: false });
  const rows = db
    .prepare("SELECT id, words_json FROM transcripts WHERE deleted_at IS NULL")
    .all()
    .map((row) => ({ ...row }));
  assert.deepEqual(rows, [
    { id: "edited", words_json: '[{"text":"Corrected"}]' },
  ]);
  assert.equal(
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE id = 'session-audio:note-a'",
        )
        .get().metadata_json,
    ).transcript_status,
    "complete",
  );
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_transcription_continuation:note-a'",
      )
      .get(),
    undefined,
  );
  assert.equal(
    db
      .prepare(
        "SELECT value_json FROM app_settings WHERE id = 'mobile_auto_summary_pending:note-a'",
      )
      .get(),
    undefined,
  );
});

test("resumed hosted live stream recognizes from_finalize Results and falls back on timeout or unacknowledged socket close", async (t) => {
  const now = Date.UTC(2026, 8, 6);
  t.mock.timers.enable({ apis: ["Date", "setTimeout", "setInterval"], now });
  fixture.provider = null;
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });

  const ackLive = new SessionLiveTranscription("note-ack", 16000, 1, () => {}, {
    startedAtMs: 6000,
    resuming: true,
    transcriptId: "cont-ack",
  });
  await settle();
  const ackSocket = fixture.sockets.at(-1);
  ackSocket.open();
  ackLive.sendAudio(new ArrayBuffer(3200));
  let ackSettled = false;
  const ackStop = ackLive.stop().then((result) => {
    ackSettled = true;
    return result;
  });
  await settle();
  ackSocket.onmessage?.({
    data: JSON.stringify({
      type: "Results",
      start: 0,
      duration: 0,
      is_final: true,
      speech_final: true,
      from_finalize: true,
      channel_index: [0, 1],
      channel: {
        alternatives: [
          { transcript: "", words: [], confidence: 1, languages: [] },
        ],
      },
    }),
  });
  await settle();
  assert.equal(ackSettled, true);
  assert.equal(await ackStop, true);
  assert.equal(ackLive.hasWords, false);
  assert.ok(ackSocket.sent.includes(JSON.stringify({ type: "CloseStream" })));

  const wordsLive = new SessionLiveTranscription(
    "note-ack-words",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-ack-words" },
  );
  await settle();
  const wordsSocket = fixture.sockets.at(-1);
  wordsSocket.open();
  wordsLive.sendAudio(new ArrayBuffer(3200));
  let wordsSettled = false;
  const wordsStop = wordsLive.stop().then((result) => {
    wordsSettled = true;
    return result;
  });
  await settle();
  wordsSocket.onmessage?.({
    data: JSON.stringify({
      type: "Results",
      start: 0,
      duration: 1,
      is_final: true,
      speech_final: true,
      from_finalize: true,
      channel_index: [0, 1],
      channel: {
        alternatives: [
          {
            transcript: "Flushed",
            words: [{ word: "Flushed", start: 0, end: 1 }],
          },
        ],
      },
    }),
  });
  await settle();
  assert.equal(wordsSettled, true);
  assert.equal(await wordsStop, true);
  assert.equal(wordsLive.hasWords, true);
  assert.equal(
    JSON.parse(fixture.transactions.at(-1)[0].params[0])[0].text,
    "Flushed",
  );

  const timedOutLive = new SessionLiveTranscription(
    "note-timeout",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-timeout" },
  );
  await settle();
  const timeoutSocket = fixture.sockets.at(-1);
  timeoutSocket.open();
  timedOutLive.sendAudio(new ArrayBuffer(3200));
  timeoutSocket.onmessage?.({ data: transcript("Tentative", false) });
  const timeoutStop = timedOutLive.stop();
  await settle();
  t.mock.timers.tick(3000);
  assert.equal(await timeoutStop, false);
  assert.equal(timedOutLive.hasWords, false);

  const closedLive = new SessionLiveTranscription(
    "note-closed",
    16000,
    1,
    () => {},
    { startedAtMs: 6000, resuming: true, transcriptId: "cont-closed" },
  );
  await settle();
  const closedSocket = fixture.sockets.at(-1);
  closedSocket.open();
  closedLive.sendAudio(new ArrayBuffer(3200));
  const closeStop = closedLive.stop();
  await settle();
  closedSocket.close();
  assert.equal(await closeStop, false);
  assert.equal(closedLive.hasWords, false);
});

test("live transcription refuses hosted and BYOK connections without AI consent and closes mid-stream on revocation", async () => {
  await revokeAiDataSharingConsent();
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });

  const hostedUpdates = [];
  const hosted = new SessionLiveTranscription(
    "note-no-consent",
    16000,
    1,
    (u) => hostedUpdates.push(u),
  );
  await settle();
  hosted.sendAudio(new ArrayBuffer(16));
  assert.equal(hostedUpdates.at(-1).status, "fallback");
  assert.equal(fixture.sockets.length, 0);
  assert.equal(fixture.failures.length, 0);
  assert.equal(await hosted.stop(), false);

  providerSession();
  const byokUpdates = [];
  const byok = new SessionLiveTranscription(
    "note-byok-no-consent",
    16000,
    1,
    (u) => byokUpdates.push(u),
  );
  await settle();
  assert.equal(byokUpdates.at(-1).status, "fallback");
  assert.equal(fixture.native.length, 0);
  assert.equal(fixture.failures.length, 0);
  assert.equal(await byok.stop(), false);

  fixture.provider = null;
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  await grantAiDataSharingConsent(["stt:anarlog"]);
  const activeUpdates = [];
  const active = new SessionLiveTranscription("note-revoke", 16000, 1, (u) =>
    activeUpdates.push(u),
  );
  await settle();
  const socket = fixture.sockets[0];
  socket.open();
  active.sendAudio(new ArrayBuffer(16));
  assert.equal(socket.sent.length, 1);

  await revokeAiDataSharingConsent();
  active.sendAudio(new ArrayBuffer(16));
  assert.equal(socket.readyState, 3);
  assert.equal(socket.sent.length, 1);
  assert.equal(activeUpdates.at(-1).status, "fallback");
  assert.equal(await active.stop(), false);
});

test("revoking AI consent while Stop is finalizing immediately cancels native drain and closes hosted finalization without operational failure", async () => {
  providerSession();
  await grantAiDataSharingConsent(["stt:assemblyai"]);
  let releaseNativeFinish;
  fixture.finalizeWait = new Promise((resolve) => {
    releaseNativeFinish = resolve;
  });
  const nativeUpdates = [];
  const nativeLive = new SessionLiveTranscription(
    "note-revoke-stop-native",
    16000,
    1,
    (update) => nativeUpdates.push(update),
  );
  await settle();
  const native = fixture.native[0];
  nativeLive.sendAudio(new ArrayBuffer(3200));
  const nativeStop = nativeLive.stop();
  await settle();
  assert.equal(native.cancelled, false);

  await revokeAiDataSharingConsent(["stt:assemblyai"]);
  assert.equal(
    native.cancelled,
    true,
    "native.cancel() must run immediately when consent is revoked during native.finish()",
  );
  assert.equal(nativeUpdates.at(-1).status, "fallback");
  native.listener.onMessage(transcript("Late words"));
  assert.equal(await nativeStop, false);
  assert.equal(fixture.transactions.length, 0);
  assert.equal(fixture.failures.length, 0);
  releaseNativeFinish?.(true);
  fixture.finalizeWait = null;

  fixture.provider = null;
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  await grantAiDataSharingConsent(["stt:anarlog"]);
  const hostedUpdates = [];
  const hostedLive = new SessionLiveTranscription(
    "note-revoke-stop-hosted",
    16000,
    1,
    (update) => hostedUpdates.push(update),
  );
  await settle();
  const socket = fixture.sockets.at(-1);
  socket.open();
  hostedLive.sendAudio(new ArrayBuffer(3200));
  const hostedStop = hostedLive.stop();
  await settle();
  assert.ok(socket.sent.includes(JSON.stringify({ type: "Finalize" })));
  assert.equal(socket.readyState, 1);

  await revokeAiDataSharingConsent(["stt:anarlog"]);
  assert.equal(socket.readyState, 3);
  assert.equal(hostedUpdates.at(-1).status, "fallback");
  assert.equal(await hostedStop, false);
  assert.equal(
    socket.sent.includes(JSON.stringify({ type: "CloseStream" })),
    false,
  );
  assert.equal(fixture.failures.length, 0);
});

test("a live stream that ends in an archive with untranscribed audio leaves that audio pending", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    fixture.db = null;
    db.close();
  });
  db.exec(
    readFileSync(
      new URL(
        "../../../../crates/db-app/migrations/20260710223922_canonical_data_model.sql",
        import.meta.url,
      ),
      "utf8",
    ),
  );
  db.exec(`INSERT INTO sessions (id) VALUES ('note-a');
    INSERT INTO session_attachments (id, session_id, source_type, source_id, metadata_json)
      VALUES ('session-audio:note-a', 'note-a', 'session_audio', 'primary', '{"transcript_status":"processing","untranscribed_audio":true}');`);
  fixture.db = db;

  await markSessionAudioTranscribed("note-a", { scheduleSummary: false });

  assert.deepEqual(
    JSON.parse(
      db
        .prepare(
          "SELECT metadata_json FROM session_attachments WHERE id = 'session-audio:note-a'",
        )
        .get().metadata_json,
    ),
    { transcript_status: "processing", untranscribed_audio: true },
  );
});

test("an unexpected hosted socket close falls back with one failure, while Stop during the handshake closes the socket quietly", async () => {
  fixture.session = session({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const updates = [];
  const dropped = new SessionLiveTranscription("note-drop", 16000, 1, (u) =>
    updates.push(u),
  );
  await settle();
  const droppedSocket = fixture.sockets.at(-1);
  droppedSocket.open();
  droppedSocket.close();
  dropped.sendAudio(new ArrayBuffer(16));
  assert.deepEqual(
    updates.map((update) => update.status),
    ["live", "fallback"],
  );
  assert.equal(droppedSocket.sent.length, 0);
  assert.equal(fixture.failures.length, 1);
  assert.equal(await dropped.stop(), false);
  assert.equal(fixture.failures.length, 1);

  const pending = new SessionLiveTranscription("note-pending", 16000, 1, (u) =>
    updates.push(u),
  );
  await settle();
  const pendingSocket = fixture.sockets.at(-1);
  pending.sendAudio(new ArrayBuffer(16));
  assert.equal(await pending.stop(), false);
  assert.equal(pendingSocket.readyState, 3);
  pendingSocket.onopen?.();
  assert.equal(pendingSocket.sent.length, 0);
  assert.equal(updates.length, 2);
  assert.equal(fixture.failures.length, 1);
  assert.equal(fixture.listeners.size, 0);
});
