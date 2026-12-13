import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";

const root = new URL("../", import.meta.url);
const fixture = (globalThis.recorderResumeFixture = {
  duration: 0,
  starts: 0,
  stops: 0,
  captureStarts: [],
  clearedPending: [],
  published: [],
  liveCaptures: [],
  markedComplete: [],
  summaries: [],
  batch: [],
  cleanups: [],
  liveResources: new Set(),
  hasWords: true,
  operationalErrors: [],
  throwOnOperationalError: true,
  preparing: null,
  recordingCaptureStart: null,
  startingStream: null,
  onStreamStop: null,
  startingLiveActivity: null,
  liveActivityEnds: 0,
  failNextAppend: false,
  failNextCatalog: false,
  preparedOptions: [],
  lastMachineState: null,
});
const mocks = {
  react: `export const useCallback = f => f;
    export const useRef = current => ({current});
    export const useState = value => [value, next => {
      if (next && typeof next === 'object' && 'phase' in next) {
        globalThis.recorderResumeFixture.lastMachineState = next;
      }
    }];`,
  "react-native": `export const Platform = {OS: 'ios'}; export const PermissionsAndroid = {}; export const Alert = {alert() {}}; export const AppState = {currentState: 'active', addEventListener: () => ({remove() {}})};`,
  "expo-audio": `const f = globalThis.recorderResumeFixture;
    export const getRecordingPermissionsAsync = async () => ({granted: true});
    export const requestRecordingPermissionsAsync = getRecordingPermissionsAsync;
    export async function setAudioModeAsync() {}
    export function useAudioStream({onBuffer}) {
      f.send = (bytes = 3200) => onBuffer({data: new ArrayBuffer(bytes), sampleRate: 16000, channels: 1});
      return {
        stream: {
          async start() {
            f.starts++;
            if (f.startingStream) await f.startingStream;
          },
          stop() {
            f.stops++;
            f.onStreamStop?.();
          },
          addListener: () => ({remove() {}}),
        },
      };
    }`,
  "@/audio/session-wav-writer": `export class SessionWavWriter {}`,
  "@/audio/prepare-session-recording": `export class RecordingResumeError extends Error {}
    export async function prepareSessionRecording(_id, options) {
      const f = globalThis.recorderResumeFixture;
      f.preparedOptions.push(options);
      if (f.preparing) await f.preparing;
      const writer = {
        file: {name: 'audio-' + f.starts + '.wav', exists: true},
        closed: false,
        previousDurationMs: f.duration,
        previousSizeBytes: f.duration > 0 ? 44 + f.duration * 32 : 0,
        durationMs: f.duration,
        append(buffer) {
          if (f.failNextAppend) {
            f.failNextAppend = false;
            throw new Error('disk full');
          }
          this.durationMs += buffer.byteLength / 32;
        },
        finalize() { this.closed = true; },
        close() { this.closed = true; },
        closeAndDiscardEmpty() { this.closed = true; this.file.exists = false; },
      };
      f.writer = writer;
      return {writer, startedAtMs: 1000};
    }`,
  "@/data/audio-catalog": `export async function recordSessionCaptureStart(id, capture) {
      const f = globalThis.recorderResumeFixture;
      if (f.recordingCaptureStart) await f.recordingCaptureStart;
      f.captureStarts.push({id, capture});
    }
    export async function clearPendingCapture(id) {
      globalThis.recorderResumeFixture.clearedPending.push(id);
    }
    export async function catalogSessionAudio(id, file) {
      const f = globalThis.recorderResumeFixture;
      if (f.failNextCatalog) {
        f.failNextCatalog = false;
        throw new Error('catalog failed');
      }
      f.duration = f.writer.durationMs;
      f.published.push({...file, duration: f.duration});
    }`,
  "@/data/live-transcription": `export class SessionLiveTranscription {
    constructor(id, rate, channels, update, capture) {const f = globalThis.recorderResumeFixture; this.hasWords = f.hasWords; f.liveCaptures.push(capture); f.liveResources.add(this);}
    sendAudio() {} async stop() {const f = globalThis.recorderResumeFixture; f.liveResources.delete(this); return !f.fallback;}
  } export async function markSessionAudioTranscribed(id, options) {globalThis.recorderResumeFixture.markedComplete.push({id, options});}`,
  "@/data/transcribe": `import {isMobileSessionCaptureActive} from '${new URL("./capture-lifecycle.ts", import.meta.url).href}';
    export async function transcribeSession(id) {globalThis.recorderResumeFixture.batch.push({id, active: isMobileSessionCaptureActive(id)});}`,
  "@/data/summarize": `export function generateSummaryAfterTranscription(id) {globalThis.recorderResumeFixture.summaries.push(id);}`,
  "@/lib/analytics": `export function captureAnalytics() {}`,
  "@/lib/error-reporting": `export function captureOperationalError(error, context) {
      const f = globalThis.recorderResumeFixture;
      f.operationalErrors.push({error, context});
      if (f.throwOnOperationalError) throw error;
    }`,
  "@/lib/ids": `let seq = 0; export const id = () => 'cont-' + (++seq);`,
  "@/lib/use-mount-effect": `export function useMountEffect(f) {const cleanup = f(); if (cleanup) globalThis.recorderResumeFixture.cleanups.push(cleanup);}`,
  "@/live-activity/meeting-recording-activity": `export async function startMeetingRecordingActivity() {
      const f = globalThis.recorderResumeFixture;
      if (f.startingLiveActivity) await f.startingLiveActivity;
    }
    export async function endMeetingRecordingActivity() {
      globalThis.recorderResumeFixture.liveActivityEnds += 1;
    }`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/")) {
      const url = new URL(`${specifier.slice(2)}.ts`, root);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});
const { useSessionRecorder } = await import("./use-session-recorder.ts");
const { getMobileCaptureActive } = await import("./capture-lifecycle.ts");

test("a saved recorder resumes the same note and starts fallback only after capture releases it", async () => {
  const recorder = useSessionRecorder("same-note", false);
  await recorder.start();
  fixture.send();
  assert.equal(await recorder.stop(), "saved");
  await recorder.start();
  fixture.send();
  fixture.fallback = true;
  assert.equal(await recorder.stop(), "saved");
  assert.deepEqual(
    fixture.published.map((file) => file.duration),
    [100, 200],
  );
  assert.deepEqual(fixture.liveCaptures, [
    { startedAtMs: 1000, resuming: false },
    { startedAtMs: 1100, resuming: true, transcriptId: "cont-1" },
  ]);
  assert.deepEqual(fixture.published[1].continuation, {
    offsetBytes: 3244,
    offsetMs: 100,
    replaceTranscriptId: "cont-1",
  });
  assert.deepEqual(fixture.captureStarts[1].capture, {
    filename: "audio-1.wav",
    startedAtMs: 1000,
    previousSizeBytes: 3244,
    previousDurationMs: 100,
    continuationTranscriptId: "cont-1",
  });
  assert.deepEqual(fixture.batch, [{ id: "same-note", active: false }]);
  assert.equal(getMobileCaptureActive(), false);
});

test("a cleanly finalized silent resumed recording marks audio complete without batch replacement or summary churn", async () => {
  fixture.fallback = false;
  fixture.hasWords = false;
  const batchCount = fixture.batch.length;
  const summaryCount = fixture.summaries.length;
  const recorder = useSessionRecorder("silent-resume", false);
  await recorder.start();
  fixture.send();
  assert.equal(await recorder.stop(), "saved");
  assert.equal(fixture.batch.length, batchCount);
  assert.equal(fixture.summaries.length, summaryCount);
  assert.deepEqual(fixture.markedComplete.at(-1), {
    id: "silent-resume",
    options: { scheduleSummary: false },
  });
  fixture.hasWords = true;
});

test("leaving during resume preparation closes the copied audio without starting the microphone", async () => {
  fixture.cleanups = [];
  let prepared;
  fixture.preparing = new Promise((resolve) => {
    prepared = resolve;
  });
  const recorder = useSessionRecorder("cancelled-note", false);
  const starts = fixture.starts;
  const start = recorder.start();
  await new Promise(setImmediate);
  for (const cleanup of fixture.cleanups) cleanup();
  prepared();
  fixture.preparing = null;
  await start;
  await new Promise(setImmediate);
  assert.equal(fixture.starts, starts);
  assert.equal(fixture.writer.closed, true);
  assert.equal(fixture.writer.file.exists, false);
  assert.equal(getMobileCaptureActive(), false);
});

test("stopping an empty resume closes transcription without replacing the saved audio", async () => {
  const published = fixture.published.length;
  const recorder = useSessionRecorder("empty-resume", false);
  await recorder.start();
  fixture.send(0);
  assert.equal(await recorder.stop(), "saved");
  assert.equal(fixture.liveResources.size, 0);
  assert.equal(fixture.published.length, published);
  assert.equal(getMobileCaptureActive(), false);
});

test("save_error during startup is not overwritten to recording and releases captureActive", async () => {
  fixture.cleanups = [];
  fixture.throwOnOperationalError = false;
  fixture.duration = 0;
  let finishLiveActivity;
  fixture.startingLiveActivity = new Promise((resolve) => {
    finishLiveActivity = resolve;
  });
  try {
    const recorder = useSessionRecorder("startup-write-error", false);
    const startPromise = recorder.start();
    await new Promise(setImmediate);
    assert.equal(getMobileCaptureActive(), true);

    fixture.failNextAppend = true;
    fixture.send();
    assert.equal(fixture.lastMachineState.phase, "save_error");
    assert.equal(fixture.lastMachineState.failure, "save_failed");
    assert.equal(getMobileCaptureActive(), false);

    finishLiveActivity();
    fixture.startingLiveActivity = null;
    await startPromise;

    assert.equal(fixture.lastMachineState.phase, "save_error");
    assert.equal(fixture.lastMachineState.failure, "save_failed");
    assert.equal(getMobileCaptureActive(), false);

    assert.equal(await recorder.retry(), "saved");
    assert.equal(fixture.lastMachineState.phase, "saved");
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.startingLiveActivity = null;
    fixture.failNextAppend = false;
    fixture.throwOnOperationalError = true;
  }
});

test("unmounting during recordSessionCaptureStart closes SessionWavWriter and clears pending capture", async () => {
  fixture.cleanups = [];
  fixture.duration = 0;
  fixture.clearedPending = [];
  let finishCaptureStart;
  fixture.recordingCaptureStart = new Promise((resolve) => {
    finishCaptureStart = resolve;
  });
  try {
    const recorder = useSessionRecorder("unmount-during-capture-start", false);
    const startsBefore = fixture.starts;
    const startPromise = recorder.start();
    await new Promise(setImmediate);

    for (const cleanup of fixture.cleanups) cleanup();
    finishCaptureStart();
    fixture.recordingCaptureStart = null;
    await startPromise;
    await new Promise(setImmediate);

    assert.equal(fixture.starts, startsBefore);
    assert.equal(fixture.writer.closed, true);
    assert.equal(fixture.writer.file.exists, false);
    assert.ok(fixture.clearedPending.includes("unmount-during-capture-start"));
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.recordingCaptureStart = null;
  }
});

test("save_error during stop releases captureActive so auth and Pro gates stay reachable", async () => {
  fixture.cleanups = [];
  fixture.throwOnOperationalError = false;
  fixture.duration = 0;
  try {
    const recorder = useSessionRecorder("stop-save-error", false);
    await recorder.start();
    assert.equal(getMobileCaptureActive(), true);
    fixture.send();
    fixture.failNextCatalog = true;

    assert.equal(await recorder.stop(), "failed");
    assert.equal(fixture.lastMachineState.phase, "save_error");
    assert.equal(fixture.lastMachineState.failure, "save_failed");
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.failNextCatalog = false;
    fixture.throwOnOperationalError = true;
  }
});

test("stream.start() rejecting with ERR_AUDIO_STREAM_START_CANCELLED after a startup write failure preserves save_error and its writer for retry", async () => {
  fixture.cleanups = [];
  fixture.throwOnOperationalError = false;
  fixture.duration = 0;
  fixture.clearedPending = [];
  const publishedBefore = fixture.published.length;
  let rejectStart;
  fixture.startingStream = new Promise((_resolve, reject) => {
    rejectStart = reject;
  });
  fixture.onStreamStop = () => {
    const cancelError = Object.assign(
      new Error("Audio stream start cancelled"),
      {
        code: "ERR_AUDIO_STREAM_START_CANCELLED",
      },
    );
    rejectStart?.(cancelError);
    rejectStart = null;
  };
  try {
    const recorder = useSessionRecorder("startup-write-error-cancelled", false);
    const startPromise = recorder.start();
    await new Promise(setImmediate);
    assert.equal(getMobileCaptureActive(), true);

    // Record one chunk before the write failure so retry() saves captured audio.
    fixture.send();
    fixture.failNextAppend = true;
    fixture.send();

    await startPromise;

    assert.equal(fixture.lastMachineState.phase, "save_error");
    assert.equal(fixture.lastMachineState.failure, "save_failed");
    assert.equal(getMobileCaptureActive(), false);
    assert.equal(fixture.writer.closed, false);
    assert.equal(fixture.writer.file.exists, true);
    assert.equal(
      fixture.clearedPending.includes("startup-write-error-cancelled"),
      false,
    );

    assert.equal(await recorder.retry(), "saved");
    assert.equal(fixture.lastMachineState.phase, "saved");
    assert.equal(fixture.writer.closed, true);
    assert.equal(fixture.published.length, publishedBefore + 1);
    assert.equal(fixture.published.at(-1).duration, 100);
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.startingStream = null;
    fixture.onStreamStop = null;
    fixture.failNextAppend = false;
    fixture.throwOnOperationalError = true;
  }
});

test("local-only recording saves audio without starting live transcription, batch fallback, or automatic summary", async () => {
  fixture.cleanups = [];
  fixture.duration = 0;
  fixture.fallback = false;
  const liveBefore = fixture.liveCaptures.length;
  const batchBefore = fixture.batch.length;
  const summariesBefore = fixture.summaries.length;
  const markedBefore = fixture.markedComplete.length;
  const publishedBefore = fixture.published.length;

  const recorder = useSessionRecorder("local-only-note", false);
  await recorder.start({ localOnly: true });
  fixture.send();
  assert.equal(await recorder.stop(), "saved");

  assert.equal(fixture.published.length, publishedBefore + 1);
  assert.equal(fixture.liveCaptures.length, liveBefore);
  assert.equal(fixture.batch.length, batchBefore);
  assert.equal(fixture.summaries.length, summariesBefore);
  assert.equal(fixture.markedComplete.length, markedBefore);
  assert.equal(fixture.preparedOptions.at(-1)?.localOnly, true);
  assert.equal(fixture.captureStarts.at(-1).capture.localOnly, true);
  assert.equal(fixture.captureStarts.at(-1).capture.skipAutoSummary, true);
  assert.equal(fixture.published.at(-1).skipAutoTranscription, true);
  assert.equal(fixture.published.at(-1).skipAutoSummary, true);
  assert.equal(getMobileCaptureActive(), false);

  // Recording without summaries persists skipAutoSummary and suppresses live automatic summary.
  await recorder.start({ localOnly: false, skipAutoSummary: true });
  fixture.send();
  assert.equal(await recorder.stop(), "saved");
  assert.equal(fixture.preparedOptions.at(-1)?.localOnly, false);
  assert.equal(fixture.captureStarts.at(-1).capture.localOnly, undefined);
  assert.equal(fixture.captureStarts.at(-1).capture.skipAutoSummary, true);
  assert.equal(fixture.published.at(-1).skipAutoTranscription, undefined);
  assert.equal(fixture.published.at(-1).skipAutoSummary, true);
  assert.equal(fixture.liveCaptures.length, liveBefore + 1);
  assert.deepEqual(fixture.markedComplete.at(-1), {
    id: "local-only-note",
    options: { scheduleSummary: false },
  });
  assert.equal(fixture.summaries.length, summariesBefore);

  // A subsequent AI-enabled recording on the same note resumes transcription and summaries normally.
  await recorder.start({ localOnly: false });
  fixture.send();
  assert.equal(await recorder.stop(), "saved");
  assert.equal(fixture.liveCaptures.length, liveBefore + 2);
  assert.equal(fixture.summaries.length, summariesBefore + 1);
});

test("a stream that stops delivering buffers while recording shows stalled until audio resumes, and Stop saves every captured buffer (FAS-138)", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  fixture.cleanups = [];
  fixture.duration = 0;
  const publishedBefore = fixture.published.length;

  const recorder = useSessionRecorder("stalled-stream", false);
  await recorder.start();
  t.mock.timers.tick(5_000);
  assert.equal(fixture.lastMachineState.phase, "stalled");

  fixture.send();
  assert.equal(fixture.lastMachineState.phase, "recording");
  t.mock.timers.tick(30_000);
  assert.equal(fixture.lastMachineState.phase, "stalled");
  assert.equal(getMobileCaptureActive(), true);

  fixture.send();
  assert.equal(fixture.lastMachineState.phase, "recording");
  t.mock.timers.tick(30_000);

  assert.equal(await recorder.stop(), "saved");
  assert.equal(fixture.lastMachineState.phase, "saved");
  assert.equal(fixture.published.length, publishedBefore + 1);
  assert.equal(fixture.published.at(-1).duration, 200);
  assert.equal(getMobileCaptureActive(), false);
});

test("unmounting in save_error keeps the WAV and its pending capture for launch recovery when the save fails again", async () => {
  fixture.cleanups = [];
  fixture.throwOnOperationalError = false;
  fixture.duration = 0;
  fixture.clearedPending = [];
  const publishedBefore = fixture.published.length;
  try {
    const recorder = useSessionRecorder("unmount-save-error", false);
    await recorder.start();
    fixture.send();
    fixture.failNextCatalog = true;
    assert.equal(await recorder.stop(), "failed");

    fixture.failNextCatalog = true;
    for (const cleanup of fixture.cleanups) cleanup();
    await new Promise(setImmediate);

    assert.equal(fixture.failNextCatalog, false);
    assert.equal(fixture.published.length, publishedBefore);
    assert.equal(fixture.writer.file.exists, true);
    assert.equal(fixture.clearedPending.includes("unmount-save-error"), false);
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.failNextCatalog = false;
    fixture.throwOnOperationalError = true;
  }
});

test("retrying a save that failed after finalize publishes the recording once with its full duration", async () => {
  fixture.cleanups = [];
  fixture.throwOnOperationalError = false;
  fixture.duration = 0;
  const publishedBefore = fixture.published.length;
  try {
    const recorder = useSessionRecorder("retry-after-finalize", false);
    await recorder.start();
    fixture.send();
    fixture.send();
    fixture.failNextCatalog = true;
    assert.equal(await recorder.stop(), "failed");
    assert.equal(fixture.lastMachineState.phase, "save_error");
    assert.equal(fixture.writer.closed, true);

    assert.equal(await recorder.retry(), "saved");
    assert.equal(fixture.lastMachineState.phase, "saved");
    assert.equal(fixture.published.length, publishedBefore + 1);
    assert.equal(fixture.published.at(-1).duration, 200);
    assert.equal(getMobileCaptureActive(), false);
  } finally {
    fixture.failNextCatalog = false;
    fixture.throwOnOperationalError = true;
  }
});
