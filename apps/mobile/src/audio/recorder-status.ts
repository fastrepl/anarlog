import type { TranscribedAudioOffset } from "@/audio/prepare-session-recording";
import type { SessionWavWriter } from "@/audio/session-wav-writer";
import type { SessionLiveTranscription } from "@/data/live-transcription";

export type RecorderPermissionFailure =
  | "permission_denied"
  | "notification_permission_denied";

export type RecorderFailure =
  | RecorderPermissionFailure
  | "start_failed"
  | "save_failed";

export type RecorderRun = {
  readonly id: number;
  readonly writer: SessionWavWriter;
  readonly live: SessionLiveTranscription | null;
  readonly startedAtMs: number;
  readonly continuationTranscriptId: string | null;
  readonly transcribedOffset: TranscribedAudioOffset | null;
  readonly localOnly: boolean;
  readonly skipAutoSummary: boolean;
};

export type RecorderMachineState =
  | { readonly phase: "idle" | "saved"; readonly failure: null }
  | {
      readonly phase: "starting";
      readonly runId: number;
      readonly run: RecorderRun | null;
      readonly stopRequested: boolean;
      readonly failure: null;
    }
  | {
      readonly phase: "recording" | "stalled";
      readonly run: RecorderRun;
      readonly watchdog: ReturnType<typeof setInterval>;
      readonly failure: null;
    }
  | {
      readonly phase: "saving";
      readonly run: RecorderRun;
      readonly failure: null;
    }
  | {
      readonly phase: "unavailable";
      readonly failure: RecorderPermissionFailure;
    }
  | {
      readonly phase: "save_error";
      readonly run: RecorderRun;
      readonly failure: "save_failed";
    }
  | { readonly phase: "error"; readonly failure: "start_failed" };

export type RecorderPhase = RecorderMachineState["phase"];

export type RecorderMachineEvent =
  | { readonly type: "start_requested"; readonly runId: number }
  | { readonly type: "stop_requested"; readonly runId: number }
  | { readonly type: "run_prepared"; readonly run: RecorderRun }
  | { readonly type: "run_released"; readonly runId: number }
  | {
      readonly type: "live_opened";
      readonly runId: number;
      readonly live: SessionLiveTranscription;
    }
  | { readonly type: "start_cancelled"; readonly runId: number }
  | { readonly type: "resume_rejected"; readonly runId: number }
  | {
      readonly type: "permission_denied";
      readonly runId: number;
      readonly failure: RecorderPermissionFailure;
    }
  | { readonly type: "start_failed"; readonly runId: number }
  | {
      readonly type: "start_completed";
      readonly runId: number;
      readonly watchdog: ReturnType<typeof setInterval>;
    }
  | { readonly type: "stream_stalled"; readonly runId: number }
  | { readonly type: "stream_resumed"; readonly runId: number }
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
    state.phase === "stalled" ||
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
  const runId =
    state.phase === "starting"
      ? state.runId
      : "run" in state
        ? state.run.id
        : null;
  const sameRun = ("run" in event ? event.run.id : event.runId) === runId;
  const starting = state.phase === "starting" && sameRun ? state : null;
  const capturing =
    (state.phase === "recording" || state.phase === "stalled") && sameRun
      ? state
      : null;
  const ignore = () => {
    console.warn(`[recorder] ignored ${event.type} in ${state.phase}`);
    return state;
  };
  switch (event.type) {
    case "start_requested":
      return canStartRecorder(state)
        ? {
            phase: "starting",
            runId: event.runId,
            run: null,
            stopRequested: false,
            failure: null,
          }
        : ignore();
    case "stop_requested":
      return starting ? { ...starting, stopRequested: true } : ignore();
    case "run_prepared":
      return starting && !starting.run
        ? { ...starting, run: event.run }
        : ignore();
    case "run_released":
      return starting?.run ? { ...starting, run: null } : ignore();
    case "live_opened":
      if (starting?.run) {
        return { ...starting, run: { ...starting.run, live: event.live } };
      }
      return capturing
        ? { ...capturing, run: { ...capturing.run, live: event.live } }
        : ignore();
    case "start_cancelled":
      return starting ? { phase: "idle", failure: null } : ignore();
    case "resume_rejected":
      return starting ? { phase: "saved", failure: null } : ignore();
    case "permission_denied":
      return starting
        ? { phase: "unavailable", failure: event.failure }
        : ignore();
    case "start_failed":
      return starting ? { phase: "error", failure: "start_failed" } : ignore();
    case "start_completed":
      return starting?.run
        ? {
            phase: "recording",
            run: starting.run,
            watchdog: event.watchdog,
            failure: null,
          }
        : ignore();
    case "stream_stalled":
      return capturing?.phase === "recording"
        ? { ...capturing, phase: "stalled" }
        : ignore();
    case "stream_resumed":
      return capturing?.phase === "stalled"
        ? { ...capturing, phase: "recording" }
        : ignore();
    case "stream_write_failed": {
      const run = starting?.run ?? capturing?.run;
      return run
        ? { phase: "save_error", run, failure: "save_failed" }
        : ignore();
    }
    case "save_started": {
      const run =
        starting?.run ??
        capturing?.run ??
        (state.phase === "save_error" && sameRun ? state.run : null);
      return run ? { phase: "saving", run, failure: null } : ignore();
    }
    case "save_succeeded":
      return state.phase === "saving" && sameRun
        ? { phase: "saved", failure: null }
        : ignore();
    case "save_failed":
      return state.phase === "saving" && sameRun
        ? { phase: "save_error", run: state.run, failure: "save_failed" }
        : ignore();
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
