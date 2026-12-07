export type RecorderPhase =
  | "idle"
  | "starting"
  | "recording"
  | "saving"
  | "saved"
  | "unavailable"
  | "save_error"
  | "error";

export type RecorderPermissionFailure =
  | "permission_denied"
  | "notification_permission_denied";

export type RecorderFailure =
  | RecorderPermissionFailure
  | "start_failed"
  | "save_failed";

export type RecorderMachineState =
  | { readonly phase: "idle"; readonly failure: null }
  | {
      readonly phase: "starting";
      readonly runId: number;
      readonly failure: null;
    }
  | {
      readonly phase: "recording";
      readonly runId: number;
      readonly failure: null;
    }
  | { readonly phase: "saving"; readonly runId: number; readonly failure: null }
  | { readonly phase: "saved"; readonly failure: null }
  | {
      readonly phase: "unavailable";
      readonly failure: RecorderPermissionFailure;
    }
  | {
      readonly phase: "save_error";
      readonly runId: number;
      readonly failure: "save_failed";
    }
  | { readonly phase: "error"; readonly failure: "start_failed" };

export type RecorderMachineEvent =
  | { readonly type: "start_requested"; readonly runId: number }
  | { readonly type: "start_cancelled"; readonly runId: number }
  | { readonly type: "resume_rejected"; readonly runId: number }
  | {
      readonly type: "permission_denied";
      readonly runId: number;
      readonly failure: RecorderPermissionFailure;
    }
  | { readonly type: "start_failed"; readonly runId: number }
  | { readonly type: "start_completed"; readonly runId: number }
  | { readonly type: "stream_write_failed"; readonly runId: number }
  | { readonly type: "save_started"; readonly runId: number }
  | { readonly type: "save_succeeded"; readonly runId: number }
  | { readonly type: "save_failed"; readonly runId: number };

export const INITIAL_RECORDER_STATE: RecorderMachineState = {
  phase: "idle",
  failure: null,
};

export function isCaptureLifecycleActive(state: RecorderMachineState): boolean {
  return (
    state.phase === "starting" ||
    state.phase === "recording" ||
    state.phase === "saving"
  );
}

export function canStartRecorder(state: RecorderMachineState): boolean {
  return (
    state.phase === "idle" ||
    state.phase === "saved" ||
    state.phase === "unavailable" ||
    state.phase === "error"
  );
}

export function transitionRecorderState(
  state: RecorderMachineState,
  event: RecorderMachineEvent,
): RecorderMachineState {
  switch (event.type) {
    case "start_requested":
      if (!canStartRecorder(state)) return state;
      return { phase: "starting", runId: event.runId, failure: null };
    case "start_cancelled":
      if (state.phase !== "starting" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "idle", failure: null };
    case "resume_rejected":
      if (state.phase !== "starting" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "saved", failure: null };
    case "permission_denied":
      if (state.phase !== "starting" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "unavailable", failure: event.failure };
    case "start_failed":
      if (state.phase !== "starting" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "error", failure: "start_failed" };
    case "start_completed":
      if (state.phase !== "starting" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "recording", runId: event.runId, failure: null };
    case "stream_write_failed":
      if (
        (state.phase !== "starting" && state.phase !== "recording") ||
        state.runId !== event.runId
      ) {
        return state;
      }
      return {
        phase: "save_error",
        runId: event.runId,
        failure: "save_failed",
      };
    case "save_started":
      if (
        (state.phase !== "starting" &&
          state.phase !== "recording" &&
          state.phase !== "save_error") ||
        state.runId !== event.runId
      ) {
        return state;
      }
      return { phase: "saving", runId: event.runId, failure: null };
    case "save_succeeded":
      if (state.phase !== "saving" || state.runId !== event.runId) {
        return state;
      }
      return { phase: "saved", failure: null };
    case "save_failed":
      if (state.phase !== "saving" || state.runId !== event.runId) {
        return state;
      }
      return {
        phase: "save_error",
        runId: event.runId,
        failure: "save_failed",
      };
  }
}

export function isRecordingStartCancelled(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    error.code === "ERR_AUDIO_STREAM_START_CANCELLED"
  );
}
