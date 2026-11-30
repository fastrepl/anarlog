import assert from "node:assert/strict";
import test from "node:test";

import {
  INITIAL_RECORDER_STATE,
  isCaptureLifecycleActive,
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

test("rejects transitioning from save_error back to recording and releases capture", () => {
  const starting = transitionRecorderState(INITIAL_RECORDER_STATE, {
    type: "start_requested",
    runId: 1,
  });
  assert.equal(starting.phase, "starting");
  assert.equal(isCaptureLifecycleActive(starting), true);

  const saveError = transitionRecorderState(starting, {
    type: "stream_write_failed",
    runId: 1,
  });
  assert.deepEqual(saveError, {
    phase: "save_error",
    runId: 1,
    failure: "save_failed",
  });
  assert.equal(isCaptureLifecycleActive(saveError), false);

  const afterLateStartComplete = transitionRecorderState(saveError, {
    type: "start_completed",
    runId: 1,
  });
  assert.deepEqual(afterLateStartComplete, saveError);
});
