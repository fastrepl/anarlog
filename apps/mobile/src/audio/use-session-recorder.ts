import {
  getRecordingPermissionsAsync,
  requestRecordingPermissionsAsync,
  setAudioModeAsync,
  useAudioStream,
  type AudioStreamBuffer,
} from "expo-audio";
import { useCallback, useRef, useState } from "react";
import { Alert, AppState, PermissionsAndroid, Platform } from "react-native";

import {
  beginMobileCapture,
  endMobileCapture,
} from "@/audio/capture-lifecycle";
import { pcmAmplitude, WAV_HEADER_BYTES } from "@/audio/pcm-wav";
import {
  prepareSessionRecording,
  RecordingResumeError,
} from "@/audio/prepare-session-recording";
import {
  canStartRecorder,
  INITIAL_RECORDER_STATE,
  isCaptureLifecycleActive,
  isRecordingStartCancelled,
  transitionRecorderState,
  type RecorderFailure,
  type RecorderMachineEvent,
  type RecorderMachineState,
  type RecorderPhase,
  type RecorderRun,
} from "@/audio/recorder-status";
import type { SessionWavWriter } from "@/audio/session-wav-writer";
import {
  catalogSessionAudio,
  clearPendingCapture,
  recordSessionCaptureStart,
} from "@/data/audio-catalog";
import {
  SessionLiveTranscription,
  markSessionAudioTranscribed,
  type LiveTranscriptionStatus,
} from "@/data/live-transcription";
import { generateSummaryAfterTranscription } from "@/data/summarize";
import { transcribeSession } from "@/data/transcribe";
import { captureAnalytics } from "@/lib/analytics";
import { captureOperationalError } from "@/lib/error-reporting";
import { id } from "@/lib/ids";
import { useMountEffect } from "@/lib/use-mount-effect";
import {
  endMeetingRecordingActivity,
  startMeetingRecordingActivity,
} from "@/live-activity/meeting-recording-activity";

const STREAM_SAMPLE_RATE = 16_000;
const STREAM_CHANNELS = 1;
// expo-audio can stop delivering buffers after an audio interruption without
// reporting isStreaming=false (FAS-138); a check without writer progress
// marks the run stalled.
const STALL_CHECK_MS = 5_000;

const capturedMs = (writer: SessionWavWriter) =>
  Math.round(writer.durationMs - writer.previousDurationMs);

export type { RecorderFailure, RecorderPhase } from "@/audio/recorder-status";

export type StopResult = "saved" | "failed" | "noop";

export function useSessionRecorder(
  sessionId: string,
  enabled: boolean,
): {
  phase: RecorderPhase;
  failure: RecorderFailure | null;
  amplitude: number;
  durationMs: number;
  liveStatus: LiveTranscriptionStatus;
  liveTranscript: string;
  skipAutoSummary: boolean;
  start: (options?: {
    localOnly?: boolean;
    skipAutoSummary?: boolean;
  }) => Promise<void>;
  stop: () => Promise<StopResult>;
  retry: () => Promise<StopResult>;
} {
  const [machineState, setMachineState] = useState<RecorderMachineState>(
    INITIAL_RECORDER_STATE,
  );
  const [amplitude, setAmplitude] = useState(0);
  const [durationMs, setDurationMs] = useState(0);
  const [liveStatus, setLiveStatus] =
    useState<LiveTranscriptionStatus>("connecting");
  const [liveTranscript, setLiveTranscript] = useState("");
  const [skipAutoSummary, setSkipAutoSummary] = useState(false);
  const stateRef = useRef<RecorderMachineState>(INITIAL_RECORDER_STATE);
  const activeRef = useRef(true);
  const runIdRef = useRef(0);
  const startRef = useRef<Promise<void> | null>(null);
  const stopOperationRef = useRef<Promise<StopResult> | null>(null);
  const captureRegisteredRef = useRef(false);
  const localOnlyRef = useRef(false);
  const skipAutoSummaryRef = useRef(false);
  const stopRef = useRef<() => Promise<StopResult>>(async () => "noop");

  const registerCapture = useCallback(() => {
    if (captureRegisteredRef.current) return;
    captureRegisteredRef.current = true;
    beginMobileCapture(sessionId, () => stopRef.current());
  }, [sessionId]);

  const unregisterCapture = useCallback(() => {
    if (!captureRegisteredRef.current) return;
    captureRegisteredRef.current = false;
    endMobileCapture(sessionId);
  }, [sessionId]);

  const dispatch = useCallback(
    (event: RecorderMachineEvent): RecorderMachineState => {
      const previous = stateRef.current;
      const next = transitionRecorderState(previous, event);
      stateRef.current = next;
      if (activeRef.current) setMachineState(next);
      if ("watchdog" in previous && !("watchdog" in next)) {
        clearInterval(previous.watchdog);
      }
      if (isCaptureLifecycleActive(next)) {
        registerCapture();
      } else {
        unregisterCapture();
      }
      return next;
    },
    [registerCapture, unregisterCapture],
  );

  const reportFailure = useCallback(
    (
      reason: RecorderFailure,
      error: unknown,
      operation: string,
      trackAnalytics = true,
    ) => {
      if (trackAnalytics) {
        captureAnalytics("recording_failed", { failure_stage: reason });
      }
      if (
        reason !== "permission_denied" &&
        reason !== "notification_permission_denied"
      ) {
        captureOperationalError(error, {
          operation,
          tags: { stage: reason },
        });
      }
    },
    [],
  );

  const endActivity = useCallback(
    () =>
      endMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_end",
        });
      }),
    [sessionId],
  );

  const releaseRun = useCallback(
    async (run: RecorderRun | null, clearPending: boolean) => {
      try {
        streamRef.current.stop();
      } catch {}
      if (!run) return;
      dispatch({ type: "run_released", runId: run.id });
      try {
        run.writer.closeAndDiscardEmpty();
        if (clearPending || !run.writer.file.exists) {
          await clearPendingCapture(sessionId);
        }
      } catch (cleanupError) {
        captureOperationalError(cleanupError, {
          operation: "recording_start_cleanup",
        });
      }
      void run.live?.stop();
    },
    [dispatch, sessionId],
  );

  const handleBuffer = useCallback(
    (buffer: AudioStreamBuffer) => {
      const current = stateRef.current;
      const run =
        current.phase === "starting" ||
        current.phase === "recording" ||
        current.phase === "stalled"
          ? current.run
          : null;
      if (!run) return;
      try {
        run.writer.append(buffer.data, buffer.sampleRate, buffer.channels);
      } catch (error) {
        dispatch({ type: "stream_write_failed", runId: run.id });
        try {
          streamRef.current.stop();
        } catch {}
        void endActivity();
        reportFailure("save_failed", error, "recording_stream_write");
        return;
      }
      if (current.phase === "stalled") {
        dispatch({ type: "stream_resumed", runId: run.id });
      }
      if (!run.localOnly) {
        const live =
          run.live ??
          new SessionLiveTranscription(
            sessionId,
            buffer.sampleRate,
            buffer.channels,
            ({ status, text }) => {
              if (!activeRef.current || run.id !== runIdRef.current) {
                return;
              }
              setLiveStatus(status);
              setLiveTranscript(text);
            },
            {
              startedAtMs: Math.round(
                run.startedAtMs + run.writer.previousDurationMs,
              ),
              resuming: run.writer.previousDurationMs > 0,
              ...(run.continuationTranscriptId
                ? { transcriptId: run.continuationTranscriptId }
                : {}),
            },
          );
        if (!run.live) dispatch({ type: "live_opened", runId: run.id, live });
        live.sendAudio(buffer.data);
      }
      if (activeRef.current) {
        setAmplitude(pcmAmplitude(buffer.data));
        setDurationMs(capturedMs(run.writer));
      }
    },
    [dispatch, endActivity, reportFailure, sessionId],
  );

  const { stream } = useAudioStream({
    sampleRate: STREAM_SAMPLE_RATE,
    channels: STREAM_CHANNELS,
    encoding: "int16",
    onBuffer: handleBuffer,
  });
  const streamRef = useRef(stream);
  streamRef.current = stream;

  const performStart = useCallback(async () => {
    const runId = ++runIdRef.current;
    const isStartingRun = () => {
      const current = stateRef.current;
      return (
        activeRef.current &&
        current.phase === "starting" &&
        current.runId === runId &&
        !current.stopRequested
      );
    };
    const abandonStart = async (clearPending: boolean) => {
      const current = stateRef.current;
      // A write failure during startup already moved this run out of starting
      // (for example to save_error); preserve that state and its writer.
      if (current.phase !== "starting" || current.runId !== runId) return;
      const writer = current.run?.writer;
      if (writer && writer.durationMs !== writer.previousDurationMs) {
        try {
          streamRef.current.stop();
        } catch {}
        return;
      }
      await releaseRun(current.run, clearPending);
      dispatch({ type: "start_cancelled", runId });
    };

    const localOnly = localOnlyRef.current;
    const noAutoSummary = localOnly || skipAutoSummaryRef.current;
    setDurationMs(0);
    setAmplitude(0);
    setLiveStatus(localOnly ? "local_only" : "connecting");
    setLiveTranscript("");
    setSkipAutoSummary(noAutoSummary);
    const startedState = dispatch({ type: "start_requested", runId });
    if (startedState.phase !== "starting" || startedState.runId !== runId) {
      return;
    }

    let pendingCaptureRecorded = false;
    try {
      let permission = await getRecordingPermissionsAsync();
      if (!permission.granted) {
        captureAnalytics("permission_requested", {
          permission: "microphone",
          entry_point: "start_listening",
          action: "request",
        });
        permission = await requestRecordingPermissionsAsync();
        captureAnalytics("permission_resolved", {
          permission: "microphone",
          entry_point: "start_listening",
          status: permission.granted ? "authorized" : "denied",
        });
      }
      if (!isStartingRun()) {
        dispatch({ type: "start_cancelled", runId });
        return;
      }
      if (!permission.granted) {
        reportFailure(
          "permission_denied",
          new Error("Microphone permission denied"),
          "recording_permission",
        );
        captureAnalytics("session_start_failed", {
          failure_stage: "microphone_permission",
        });
        dispatch({
          type: "permission_denied",
          runId,
          failure: "permission_denied",
        });
        return;
      }

      if (Platform.OS === "android" && Number(Platform.Version) >= 33) {
        const notificationPermission = await PermissionsAndroid.request(
          PermissionsAndroid.PERMISSIONS.POST_NOTIFICATIONS,
        );
        if (!isStartingRun()) {
          dispatch({ type: "start_cancelled", runId });
          return;
        }
        if (notificationPermission !== PermissionsAndroid.RESULTS.GRANTED) {
          reportFailure(
            "notification_permission_denied",
            new Error("Recording notification permission denied"),
            "recording_notification_permission",
          );
          dispatch({
            type: "permission_denied",
            runId,
            failure: "notification_permission_denied",
          });
          return;
        }
      }

      await setAudioModeAsync({
        allowsRecording: true,
        playsInSilentMode: true,
        allowsBackgroundRecording: true,
        interruptionMode: "doNotMix",
      });
      if (!isStartingRun()) {
        dispatch({ type: "start_cancelled", runId });
        return;
      }

      const prepared = await prepareSessionRecording(sessionId, { localOnly });
      const continuationTranscriptId =
        !localOnly && prepared.writer.previousDurationMs > 0 ? id() : null;
      const previousSizeBytes = prepared.writer.previousSizeBytes;
      const previousDurationMs = Math.round(prepared.writer.previousDurationMs);
      const transcribedOffset =
        prepared.transcribedOffset !== undefined
          ? prepared.transcribedOffset
          : previousSizeBytes > WAV_HEADER_BYTES
            ? {
                offsetBytes: previousSizeBytes,
                offsetMs: previousDurationMs,
              }
            : null;
      dispatch({
        type: "run_prepared",
        run: {
          id: runId,
          writer: prepared.writer,
          live: null,
          startedAtMs: prepared.startedAtMs,
          continuationTranscriptId,
          transcribedOffset,
          localOnly,
          skipAutoSummary: noAutoSummary,
        },
      });
      if (!isStartingRun()) return await abandonStart(false);
      const transcribedDiffersFromPrevious =
        previousSizeBytes > 0 &&
        (transcribedOffset === null ||
          transcribedOffset.offsetBytes !== previousSizeBytes ||
          Math.round(transcribedOffset.offsetMs) !== previousDurationMs);

      await recordSessionCaptureStart(sessionId, {
        filename: prepared.writer.file.name,
        startedAtMs: prepared.startedAtMs,
        previousSizeBytes,
        previousDurationMs,
        ...(continuationTranscriptId ? { continuationTranscriptId } : {}),
        ...(transcribedDiffersFromPrevious
          ? {
              transcribedOffsetBytes: transcribedOffset?.offsetBytes ?? 0,
              transcribedOffsetMs: Math.round(transcribedOffset?.offsetMs ?? 0),
            }
          : {}),
        ...(localOnly ? { localOnly: true } : {}),
        ...(noAutoSummary ? { skipAutoSummary: true } : {}),
      });
      pendingCaptureRecorded = true;
      if (!isStartingRun()) return await abandonStart(true);

      await stream.start();
      if (!isStartingRun()) return await abandonStart(true);

      await startMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_start",
        });
      });
      if (!isStartingRun()) {
        await endActivity();
        return await abandonStart(true);
      }

      let checkedMs = -1;
      const watchdog = setInterval(() => {
        const current = stateRef.current;
        if (current.phase !== "recording") return;
        if (current.run.writer.durationMs === checkedMs) {
          dispatch({ type: "stream_stalled", runId });
        }
        checkedMs = current.run.writer.durationMs;
      }, STALL_CHECK_MS);
      const recordingState = dispatch({
        type: "start_completed",
        runId,
        watchdog,
      });
      if (recordingState.phase !== "recording") {
        clearInterval(watchdog);
        return;
      }
      const startMode = localOnlyRef.current
        ? "local_only"
        : "live_with_batch_fallback";
      captureAnalytics("recording_started", {
        entry_point: "mobile_recorder",
        transcription_mode: startMode,
      });
      captureAnalytics("session_started", {
        entry_point: "mobile_recorder",
        transcription_mode: startMode,
      });
    } catch (error) {
      const current = stateRef.current;
      if (current.phase !== "starting" || current.runId !== runId) return;
      await releaseRun(current.run, pendingCaptureRecorded);
      await endActivity();
      if (error instanceof RecordingResumeError) {
        if (activeRef.current)
          Alert.alert("Couldn’t resume recording", error.message);
        dispatch({ type: "resume_rejected", runId });
        return;
      }
      if (isRecordingStartCancelled(error) || !isStartingRun()) {
        dispatch({ type: "start_cancelled", runId });
        return;
      }
      dispatch({ type: "start_failed", runId });
      reportFailure("start_failed", error, "recording_start");
      captureAnalytics("session_start_failed", {
        failure_stage: "capture_start",
      });
    }
  }, [dispatch, endActivity, releaseRun, reportFailure, sessionId, stream]);

  const start = useCallback(
    (options?: {
      localOnly?: boolean;
      skipAutoSummary?: boolean;
    }): Promise<void> => {
      const currentOperation = startRef.current;
      if (currentOperation) return currentOperation;
      if (!canStartRecorder(stateRef.current)) {
        return Promise.resolve();
      }
      if (stopOperationRef.current) return Promise.resolve();
      if (options?.localOnly !== undefined) {
        localOnlyRef.current = options.localOnly;
      }
      if (options?.skipAutoSummary !== undefined) {
        skipAutoSummaryRef.current = options.skipAutoSummary;
      } else if (options?.localOnly !== undefined) {
        skipAutoSummaryRef.current = options.localOnly;
      }
      const operation = performStart();
      startRef.current = operation;
      const clearOperation = () => {
        if (startRef.current === operation) startRef.current = null;
      };
      void operation.then(clearOperation, clearOperation);
      return operation;
    },
    [performStart],
  );

  useMountEffect(() => {
    activeRef.current = true;
    if (!enabled) return;
    void start();
  });

  useMountEffect(() => {
    const subscription = stream.addListener(
      "audioStreamStatus",
      ({ isStreaming }) => {
        const current = stateRef.current;
        if (
          !isStreaming &&
          (current.phase === "starting" ||
            current.phase === "recording" ||
            current.phase === "stalled")
        ) {
          void stopRef.current();
        }
      },
    );
    return () => subscription.remove();
  });

  useMountEffect(() => {
    let previousState = AppState.currentState;
    const subscription = AppState.addEventListener("change", (nextState) => {
      const returnedFromSettings =
        previousState !== "active" &&
        nextState === "active" &&
        stateRef.current.phase === "unavailable";
      previousState = nextState;
      if (returnedFromSettings) void start();
    });
    return () => subscription.remove();
  });

  const performStop = async (): Promise<StopResult> => {
    const requested = stateRef.current;
    if (requested.phase === "starting") {
      dispatch({ type: "stop_requested", runId: requested.runId });
    }
    await startRef.current?.catch(() => {});
    const current = stateRef.current;
    if (
      current.phase !== "starting" &&
      current.phase !== "recording" &&
      current.phase !== "stalled" &&
      current.phase !== "save_error"
    ) {
      if (!isCaptureLifecycleActive(current)) unregisterCapture();
      return "noop";
    }
    if (!current.run) {
      await endActivity();
      if (current.phase === "starting") {
        dispatch({ type: "start_cancelled", runId: current.runId });
      }
      return "noop";
    }
    const runId = current.run.id;
    const savingState = dispatch({ type: "save_started", runId });
    if (savingState.phase !== "saving") return "noop";
    const { run } = savingState;
    try {
      try {
        streamRef.current.stop();
      } catch {}
      await endActivity();
      const { writer, live, localOnly, transcribedOffset } = run;
      if (writer.durationMs === writer.previousDurationMs) {
        await live?.stop();
        writer.closeAndDiscardEmpty();
        await clearPendingCapture(sessionId);
        dispatch({ type: "save_succeeded", runId });
        return "saved";
      }
      writer.finalize();
      const continuation =
        transcribedOffset && transcribedOffset.offsetBytes > WAV_HEADER_BYTES
          ? {
              offsetBytes: transcribedOffset.offsetBytes,
              offsetMs: Math.round(transcribedOffset.offsetMs),
              ...(run.continuationTranscriptId
                ? { replaceTranscriptId: run.continuationTranscriptId }
                : {}),
            }
          : undefined;
      await catalogSessionAudio(sessionId, {
        source: "recording",
        filename: writer.file.name,
        contentType: "audio/wav",
        ...(continuation ? { continuation } : {}),
        ...(localOnly ? { skipAutoTranscription: true } : {}),
        ...(run.skipAutoSummary ? { skipAutoSummary: true } : {}),
      });
      const liveComplete = localOnly
        ? false
        : await (live?.stop() ?? Promise.resolve(false));
      if (localOnly && live) {
        await live.stop();
      }
      const hasNewWords = live?.hasWords ?? true;
      let transcriptionMode = localOnly
        ? "local_only"
        : liveComplete
          ? "live"
          : "batch_fallback";
      if (!localOnly && liveComplete) {
        const scheduleSummary = hasNewWords && !run.skipAutoSummary;
        await markSessionAudioTranscribed(sessionId, {
          scheduleSummary,
        })
          .then(() => {
            if (scheduleSummary) generateSummaryAfterTranscription(sessionId);
          })
          .catch((error) => {
            transcriptionMode = "batch_fallback";
            captureOperationalError(error, {
              operation: "transcription_live_mark_complete",
              tags: { mode: "live" },
            });
          });
      }
      const properties = {
        duration_seconds: Math.round(capturedMs(writer) / 1_000),
        completion_reason: "user_stopped",
        transcription_requested: !localOnly,
        transcription_mode: transcriptionMode,
      };
      captureAnalytics("recording_completed", properties);
      captureAnalytics("session_completed", properties);
      dispatch({ type: "save_succeeded", runId });
      if (!localOnly && transcriptionMode === "batch_fallback")
        void transcribeSession(sessionId, { automatic: true });
      return "saved";
    } catch (error) {
      if (!activeRef.current) {
        try {
          run.writer.close();
        } catch {}
        void run.live?.stop();
      }
      dispatch({ type: "save_failed", runId });
      reportFailure(
        "save_failed",
        error,
        "recording_save",
        current.phase !== "save_error",
      );
      return "failed";
    }
  };

  const stop = (): Promise<StopResult> => {
    const currentOperation = stopOperationRef.current;
    if (currentOperation) return currentOperation;
    const operation = performStop();
    stopOperationRef.current = operation;
    const clearOperation = () => {
      if (stopOperationRef.current === operation) {
        stopOperationRef.current = null;
      }
    };
    void operation.then(clearOperation, clearOperation);
    return operation;
  };

  const retry = async (): Promise<StopResult> => {
    const current = stateRef.current;
    if (current.phase === "save_error") {
      return stop();
    }
    if (current.phase === "unavailable" || current.phase === "error") {
      await start();
    }
    return "noop";
  };

  stopRef.current = stop;
  useMountEffect(() => () => {
    activeRef.current = false;
    void stopRef.current().then(unregisterCapture, unregisterCapture);
  });

  return {
    phase: machineState.phase,
    failure: machineState.failure,
    amplitude,
    durationMs,
    liveStatus,
    liveTranscript,
    skipAutoSummary,
    start,
    stop,
    retry,
  };
}
