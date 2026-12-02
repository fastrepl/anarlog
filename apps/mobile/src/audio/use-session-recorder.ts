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
  type TranscribedAudioOffset,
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
  const writerRef = useRef<SessionWavWriter | null>(null);
  const liveRef = useRef<SessionLiveTranscription | null>(null);
  const runIdRef = useRef(0);
  const stopRequestedRunIdRef = useRef<number | null>(null);
  const startRef = useRef<Promise<void> | null>(null);
  const stopOperationRef = useRef<Promise<StopResult> | null>(null);
  const completionTrackedRef = useRef(false);
  const reportedFailureRef = useRef<RecorderFailure | null>(null);
  const durationRef = useRef(0);
  const captureStartedAtRef = useRef(0);
  const continuationTranscriptIdRef = useRef<string | null>(null);
  const transcribedOffsetRef = useRef<TranscribedAudioOffset | null>(null);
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
      const next = transitionRecorderState(stateRef.current, event);
      stateRef.current = next;
      if (activeRef.current) setMachineState(next);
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
    (reason: RecorderFailure, error: unknown, operation: string) => {
      if (reportedFailureRef.current !== reason) {
        reportedFailureRef.current = reason;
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

  const discardUnstartedWriter = useCallback(
    async (writer: SessionWavWriter | null, clearPending: boolean) => {
      if (!writer) return;
      try {
        writer.closeAndDiscardEmpty();
        if (clearPending || !writer.file.exists) {
          await clearPendingCapture(sessionId);
        }
      } catch (cleanupError) {
        captureOperationalError(cleanupError, {
          operation: "recording_start_cleanup",
        });
      }
    },
    [sessionId],
  );

  const cleanupStartResources = useCallback(
    async (options: { clearPending: boolean; endActivity: boolean }) => {
      try {
        streamRef.current.stop();
      } catch {}
      const writer = writerRef.current;
      writerRef.current = null;
      continuationTranscriptIdRef.current = null;
      transcribedOffsetRef.current = null;
      await discardUnstartedWriter(writer, options.clearPending);
      const live = liveRef.current;
      liveRef.current = null;
      void live?.stop();
      if (options.endActivity) {
        await endMeetingRecordingActivity(sessionId).catch((activityError) => {
          captureOperationalError(activityError, {
            operation: "recording_live_activity_end",
          });
        });
      }
    },
    [discardUnstartedWriter, sessionId],
  );

  const handleBuffer = useCallback(
    (buffer: AudioStreamBuffer) => {
      const current = stateRef.current;
      if (current.phase !== "starting" && current.phase !== "recording") {
        return;
      }
      const writer = writerRef.current;
      if (!writer) return;
      const runId = current.runId;
      try {
        writer.append(buffer.data, buffer.sampleRate, buffer.channels);
      } catch (error) {
        dispatch({ type: "stream_write_failed", runId });
        try {
          streamRef.current.stop();
        } catch {}
        void endMeetingRecordingActivity(sessionId).catch((activityError) => {
          captureOperationalError(activityError, {
            operation: "recording_live_activity_end",
          });
        });
        reportFailure("save_failed", error, "recording_stream_write");
        return;
      }
      if (!localOnlyRef.current) {
        liveRef.current ??= new SessionLiveTranscription(
          sessionId,
          buffer.sampleRate,
          buffer.channels,
          ({ status, text }) => {
            if (!activeRef.current || runId !== runIdRef.current) {
              return;
            }
            setLiveStatus(status);
            setLiveTranscript(text);
          },
          {
            startedAtMs: Math.round(
              captureStartedAtRef.current + writer.previousDurationMs,
            ),
            resuming: writer.previousDurationMs > 0,
            ...(continuationTranscriptIdRef.current
              ? { transcriptId: continuationTranscriptIdRef.current }
              : {}),
          },
        );
        liveRef.current?.sendAudio(buffer.data);
      }
      durationRef.current = Math.round(
        writer.durationMs - writer.previousDurationMs,
      );
      if (activeRef.current) {
        setAmplitude(pcmAmplitude(buffer.data));
        setDurationMs(durationRef.current);
      }
    },
    [dispatch, reportFailure, sessionId],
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
    stopRequestedRunIdRef.current = null;
    const isStartingRun = () =>
      activeRef.current &&
      stopRequestedRunIdRef.current !== runId &&
      stateRef.current.phase === "starting" &&
      stateRef.current.runId === runId;

    const localOnly = localOnlyRef.current;
    const noAutoSummary = localOnly || skipAutoSummaryRef.current;
    completionTrackedRef.current = false;
    durationRef.current = 0;
    setDurationMs(0);
    setAmplitude(0);
    setLiveStatus(localOnly ? "local_only" : "connecting");
    setLiveTranscript("");
    setSkipAutoSummary(noAutoSummary);
    reportedFailureRef.current = null;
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
      if (!isStartingRun()) {
        await discardUnstartedWriter(prepared.writer, false);
        dispatch({ type: "start_cancelled", runId });
        return;
      }
      writerRef.current = prepared.writer;
      captureStartedAtRef.current = prepared.startedAtMs;
      const continuationTranscriptId =
        !localOnly && prepared.writer.previousDurationMs > 0 ? id() : null;
      continuationTranscriptIdRef.current = continuationTranscriptId;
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
      transcribedOffsetRef.current = transcribedOffset;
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
      if (!isStartingRun()) {
        await cleanupStartResources({ clearPending: true, endActivity: false });
        dispatch({ type: "start_cancelled", runId });
        return;
      }

      await stream.start();
      if (!isStartingRun()) {
        // A write failure during startup already transitioned out of starting
        // (for example to save_error); preserve that state and its writer.
        if (
          stateRef.current.phase !== "starting" ||
          stateRef.current.runId !== runId
        ) {
          return;
        }
        const writer = writerRef.current;
        if (!writer || writer.durationMs === writer.previousDurationMs) {
          await cleanupStartResources({
            clearPending: true,
            endActivity: false,
          });
          dispatch({ type: "start_cancelled", runId });
        } else {
          try {
            streamRef.current.stop();
          } catch {}
        }
        return;
      }

      await startMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_start",
        });
      });
      if (!isStartingRun()) {
        await endMeetingRecordingActivity(sessionId).catch((activityError) => {
          captureOperationalError(activityError, {
            operation: "recording_live_activity_end",
          });
        });
        if (
          stateRef.current.phase !== "starting" ||
          stateRef.current.runId !== runId
        ) {
          return;
        }
        const writer = writerRef.current;
        if (!writer || writer.durationMs === writer.previousDurationMs) {
          await cleanupStartResources({
            clearPending: true,
            endActivity: false,
          });
          dispatch({ type: "start_cancelled", runId });
        } else {
          try {
            streamRef.current.stop();
          } catch {}
        }
        return;
      }

      const recordingState = dispatch({ type: "start_completed", runId });
      if (
        recordingState.phase !== "recording" ||
        recordingState.runId !== runId
      ) {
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
      if (
        stateRef.current.phase !== "starting" ||
        stateRef.current.runId !== runId
      ) {
        return;
      }
      await cleanupStartResources({
        clearPending: pendingCaptureRecorded,
        endActivity: true,
      });
      if (error instanceof RecordingResumeError) {
        if (activeRef.current)
          Alert.alert("Couldn’t resume recording", error.message);
        dispatch({ type: "resume_rejected", runId });
        return;
      }
      if (
        isRecordingStartCancelled(error) ||
        !activeRef.current ||
        stopRequestedRunIdRef.current === runId
      ) {
        dispatch({ type: "start_cancelled", runId });
        return;
      }
      dispatch({ type: "start_failed", runId });
      reportFailure("start_failed", error, "recording_start");
      captureAnalytics("session_start_failed", {
        failure_stage: "capture_start",
      });
    }
  }, [
    cleanupStartResources,
    discardUnstartedWriter,
    dispatch,
    reportFailure,
    sessionId,
    stream,
  ]);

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
      if (stopOperationRef.current || writerRef.current)
        return Promise.resolve();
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
          (current.phase === "starting" || current.phase === "recording")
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
    if (stateRef.current.phase === "starting") {
      stopRequestedRunIdRef.current = stateRef.current.runId;
    }
    await startRef.current?.catch(() => {});
    const current = stateRef.current;
    if (
      current.phase !== "starting" &&
      current.phase !== "recording" &&
      current.phase !== "save_error"
    ) {
      if (!isCaptureLifecycleActive(current)) unregisterCapture();
      return "noop";
    }
    if (!writerRef.current) {
      await endMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_end",
        });
      });
      if (current.phase === "starting") {
        dispatch({ type: "start_cancelled", runId: current.runId });
      } else if (!isCaptureLifecycleActive(current)) {
        unregisterCapture();
      }
      return "noop";
    }
    const runId = current.runId;
    const savingState = dispatch({ type: "save_started", runId });
    if (savingState.phase !== "saving" || savingState.runId !== runId) {
      return "noop";
    }
    try {
      try {
        streamRef.current.stop();
      } catch {}
      await endMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_end",
        });
      });
      const writer = writerRef.current;
      if (!writer) throw new Error("Recording file is unavailable");
      const live = liveRef.current;
      if (writer.durationMs === writer.previousDurationMs) {
        await live?.stop();
        writer.closeAndDiscardEmpty();
        await clearPendingCapture(sessionId);
        writerRef.current = null;
        continuationTranscriptIdRef.current = null;
        transcribedOffsetRef.current = null;
        liveRef.current = null;
        dispatch({ type: "save_succeeded", runId });
        return "saved";
      }
      writer.finalize();
      const localOnly = localOnlyRef.current;
      const noAutoSummary = localOnly || skipAutoSummaryRef.current;
      const transcribedOffset = transcribedOffsetRef.current;
      const continuation =
        transcribedOffset && transcribedOffset.offsetBytes > WAV_HEADER_BYTES
          ? {
              offsetBytes: transcribedOffset.offsetBytes,
              offsetMs: Math.round(transcribedOffset.offsetMs),
              ...(continuationTranscriptIdRef.current
                ? { replaceTranscriptId: continuationTranscriptIdRef.current }
                : {}),
            }
          : undefined;
      await catalogSessionAudio(sessionId, {
        source: "recording",
        filename: writer.file.name,
        contentType: "audio/wav",
        ...(continuation ? { continuation } : {}),
        ...(localOnly ? { skipAutoTranscription: true } : {}),
        ...(noAutoSummary ? { skipAutoSummary: true } : {}),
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
        const scheduleSummary = hasNewWords && !noAutoSummary;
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
      if (!completionTrackedRef.current) {
        completionTrackedRef.current = true;
        const properties = {
          duration_seconds: Math.round(durationRef.current / 1_000),
          completion_reason: "user_stopped",
          transcription_requested: !localOnly,
          transcription_mode: transcriptionMode,
        };
        captureAnalytics("recording_completed", properties);
        captureAnalytics("session_completed", properties);
      }
      writerRef.current = null;
      continuationTranscriptIdRef.current = null;
      transcribedOffsetRef.current = null;
      liveRef.current = null;
      dispatch({ type: "save_succeeded", runId });
      if (!localOnly && transcriptionMode === "batch_fallback")
        void transcribeSession(sessionId, { automatic: true });
      return "saved";
    } catch (error) {
      if (!activeRef.current) {
        const writer = writerRef.current;
        writerRef.current = null;
        continuationTranscriptIdRef.current = null;
        transcribedOffsetRef.current = null;
        try {
          writer?.close();
        } catch {}
        const live = liveRef.current;
        liveRef.current = null;
        void live?.stop();
      }
      dispatch({ type: "save_failed", runId });
      reportFailure("save_failed", error, "recording_save");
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
    if (writerRef.current && current.phase === "save_error") {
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
    if (stateRef.current.phase === "starting") {
      stopRequestedRunIdRef.current = stateRef.current.runId;
    }
    runIdRef.current += 1;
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
