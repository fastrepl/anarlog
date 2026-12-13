import assert from "node:assert/strict";
import test from "node:test";

import {
  isRecordingStartCancelled,
  transitionRecorderState,
} from "./recorder-status.ts";

test("recognizes a native stop during recording startup as cancellation", () => {
  const error = Object.assign(new Error("Audio stream startup was cancelled"), {
    code: "ERR_AUDIO_STREAM_START_CANCELLED",
  });
  assert.equal(isRecordingStartCancelled(error), true);
});

test("keeps initialization and permission failures on the error path", () => {
  for (const error of [
    { code: "ERR_AUDIO_STREAM_INITIALIZATION" },
    { code: "ERR_AUDIO_RECORDING_SERVICE" },
    { code: "ERR_AUDIO_PERMISSIONS" },
    new Error("Audio stream startup was cancelled"),
    null,
    undefined,
  ]) {
    assert.equal(isRecordingStartCancelled(error), false);
  }
});

test("recorder transitions keep each run with its state and ignore stale or out-of-phase events", (t) => {
  t.mock.method(console, "warn", () => {});
  const run = { id: 1, live: null };
  const live = { stop() {} };
  const watchdog = 7;
  const idle = { phase: "idle", failure: null };
  const saved = { phase: "saved", failure: null };
  const unavailable = { phase: "unavailable", failure: "permission_denied" };
  const error = { phase: "error", failure: "start_failed" };
  const starting = {
    phase: "starting",
    runId: 1,
    run: null,
    stopRequested: false,
    failure: null,
  };
  const prepared = { ...starting, run };
  const recording = { phase: "recording", run, watchdog, failure: null };
  const stalled = { ...recording, phase: "stalled" };
  const saving = { phase: "saving", run, failure: null };
  const saveError = { phase: "save_error", run, failure: "save_failed" };
  const ev = (type, extra = {}) => ({ type, runId: 1, ...extra });

  for (const [from, event, expected] of [
    [idle, ev("start_requested"), starting],
    [saved, ev("start_requested"), starting],
    [unavailable, ev("start_requested"), starting],
    [error, ev("start_requested"), starting],
    [recording, ev("start_requested"), recording],
    [saveError, ev("start_requested"), saveError],
    [starting, ev("stop_requested"), { ...starting, stopRequested: true }],
    [recording, ev("stop_requested"), recording],
    [starting, { type: "run_prepared", run }, prepared],
    [prepared, { type: "run_prepared", run: { ...run } }, prepared],
    [prepared, ev("run_released"), starting],
    [starting, ev("live_opened", { live }), starting],
    [
      prepared,
      ev("live_opened", { live }),
      { ...prepared, run: { ...run, live } },
    ],
    [
      stalled,
      ev("live_opened", { live }),
      { ...stalled, run: { ...run, live } },
    ],
    [
      recording,
      ev("live_opened", { live }),
      { ...recording, run: { ...run, live } },
    ],
    [saving, ev("live_opened", { live }), saving],
    [starting, ev("start_cancelled"), idle],
    [starting, ev("resume_rejected"), saved],
    [
      starting,
      ev("permission_denied", { failure: "notification_permission_denied" }),
      { phase: "unavailable", failure: "notification_permission_denied" },
    ],
    [starting, ev("start_failed"), error],
    [recording, ev("start_cancelled"), recording],
    [starting, ev("start_completed", { watchdog }), starting],
    [prepared, ev("start_completed", { watchdog }), recording],
    [recording, ev("stream_stalled"), stalled],
    [stalled, ev("stream_stalled"), stalled],
    [saving, ev("stream_stalled"), saving],
    [stalled, ev("stream_resumed"), recording],
    [recording, ev("stream_resumed"), recording],
    [prepared, ev("stream_write_failed"), saveError],
    [recording, ev("stream_write_failed"), saveError],
    [stalled, ev("stream_write_failed"), saveError],
    [starting, ev("stream_write_failed"), starting],
    [prepared, ev("save_started"), saving],
    [recording, ev("save_started"), saving],
    [stalled, ev("save_started"), saving],
    [saveError, ev("save_started"), saving],
    [starting, ev("save_started"), starting],
    [saving, ev("save_started"), saving],
    [saving, ev("save_succeeded"), saved],
    [saving, ev("save_failed"), saveError],
    [recording, ev("save_succeeded"), recording],
    [prepared, ev("start_completed", { runId: 2, watchdog }), prepared],
    [recording, ev("stream_write_failed", { runId: 2 }), recording],
    [recording, ev("stream_stalled", { runId: 2 }), recording],
    [saving, ev("save_failed", { runId: 2 }), saving],
    [saveError, ev("save_started", { runId: 2 }), saveError],
  ]) {
    const next = transitionRecorderState(from, event);
    const label = `${from.phase} + ${event.type} (run ${event.run?.id ?? event.runId})`;
    if (expected === from) assert.equal(next, from, label);
    else assert.deepEqual(next, expected, label);
  }
});
