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
import { pcmAmplitude } from "@/audio/pcm-wav";
import {
  prepareSessionRecording,
  RecordingResumeError,
} from "@/audio/prepare-session-recording";
import {
  isRecordingStartCancelled,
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

export type { RecorderPhase } from "@/audio/recorder-status";

export type RecorderFailure =
  | "permission_denied"
  | "notification_permission_denied"
  | "start_failed"
  | "media_services_reset"
  | "native_error"
  | "save_failed";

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
  start: () => Promise<void>;
  stop: () => Promise<StopResult>;
  retry: () => Promise<StopResult>;
} {
  const [phase, setPhaseState] = useState<RecorderPhase>("idle");
  const [failure, setFailure] = useState<RecorderFailure | null>(null);
  const [amplitude, setAmplitude] = useState(0);
  const [durationMs, setDurationMs] = useState(0);
  const [liveStatus, setLiveStatus] =
    useState<LiveTranscriptionStatus>("connecting");
  const [liveTranscript, setLiveTranscript] = useState("");
  const phaseRef = useRef<RecorderPhase>("idle");
  const activeRef = useRef(true);
  const writerRef = useRef<SessionWavWriter | null>(null);
  const liveRef = useRef<SessionLiveTranscription | null>(null);
  const startGenerationRef = useRef(0);
  const startRef = useRef<Promise<void> | null>(null);
  const stopOperationRef = useRef<Promise<StopResult> | null>(null);
  const completionTrackedRef = useRef(false);
  const reportedFailureRef = useRef<string | null>(null);
  const durationRef = useRef(0);
  const captureStartedAtRef = useRef(0);
  const continuationTranscriptIdRef = useRef<string | null>(null);
  const captureRegisteredRef = useRef(false);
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

  const setPhase = useCallback((next: RecorderPhase) => {
    phaseRef.current = next;
    if (activeRef.current) setPhaseState(next);
  }, []);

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
      if (activeRef.current) setFailure(reason);
    },
    [],
  );

  const handleBuffer = useCallback(
    (buffer: AudioStreamBuffer) => {
      if (phaseRef.current !== "starting" && phaseRef.current !== "recording") {
        return;
      }
      const writer = writerRef.current;
      if (!writer) return;
      try {
        writer.append(buffer.data, buffer.sampleRate, buffer.channels);
      } catch (error) {
        reportFailure("save_failed", error, "recording_stream_write");
        setPhase("save_error");
        try {
          streamRef.current.stop();
        } catch {}
        void endMeetingRecordingActivity(sessionId).catch((activityError) => {
          captureOperationalError(activityError, {
            operation: "recording_live_activity_end",
          });
        });
        return;
      }
      const generation = startGenerationRef.current;
      liveRef.current ??= new SessionLiveTranscription(
        sessionId,
        buffer.sampleRate,
        buffer.channels,
        ({ status, text }) => {
          if (!activeRef.current || generation !== startGenerationRef.current) {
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
      durationRef.current = Math.round(
        writer.durationMs - writer.previousDurationMs,
      );
      if (activeRef.current) {
        setAmplitude(pcmAmplitude(buffer.data));
        setDurationMs(durationRef.current);
      }
    },
    [reportFailure, sessionId, setPhase],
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
    const generation = ++startGenerationRef.current;
    const isCurrent = () =>
      activeRef.current && generation === startGenerationRef.current;
    completionTrackedRef.current = false;
    durationRef.current = 0;
    setDurationMs(0);
    setAmplitude(0);
    setLiveStatus("connecting");
    setLiveTranscript("");
    setFailure(null);
    reportedFailureRef.current = null;
    setPhase("starting");
    registerCapture();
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
      if (!isCurrent()) return;
      if (!permission.granted) {
        reportFailure(
          "permission_denied",
          new Error("Microphone permission denied"),
          "recording_permission",
        );
        captureAnalytics("session_start_failed", {
          failure_stage: "microphone_permission",
        });
        unregisterCapture();
        setPhase("unavailable");
        return;
      }

      if (Platform.OS === "android" && Number(Platform.Version) >= 33) {
        const notificationPermission = await PermissionsAndroid.request(
          PermissionsAndroid.PERMISSIONS.POST_NOTIFICATIONS,
        );
        if (!isCurrent()) return;
        if (notificationPermission !== PermissionsAndroid.RESULTS.GRANTED) {
          reportFailure(
            "notification_permission_denied",
            new Error("Recording notification permission denied"),
            "recording_notification_permission",
          );
          unregisterCapture();
          setPhase("unavailable");
          return;
        }
      }

      await setAudioModeAsync({
        allowsRecording: true,
        playsInSilentMode: true,
        allowsBackgroundRecording: true,
        interruptionMode: "doNotMix",
      });
      if (!isCurrent()) return;
      const prepared = await prepareSessionRecording(sessionId);
      writerRef.current = prepared.writer;
      captureStartedAtRef.current = prepared.startedAtMs;
      const continuationTranscriptId =
        prepared.writer.previousDurationMs > 0 ? id() : null;
      continuationTranscriptIdRef.current = continuationTranscriptId;
      if (!isCurrent()) {
        phaseRef.current = "recording";
        return;
      }
      await recordSessionCaptureStart(sessionId, {
        filename: prepared.writer.file.name,
        startedAtMs: prepared.startedAtMs,
        previousSizeBytes: prepared.writer.previousSizeBytes,
        previousDurationMs: Math.round(prepared.writer.previousDurationMs),
        ...(continuationTranscriptId ? { continuationTranscriptId } : {}),
      });
      if (!isCurrent()) {
        phaseRef.current = "recording";
        return;
      }
      await stream.start();
      if (!isCurrent()) {
        phaseRef.current = "recording";
        return;
      }
      await startMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_start",
        });
      });
      captureAnalytics("recording_started", {
        entry_point: "mobile_recorder",
        transcription_mode: "live_with_batch_fallback",
      });
      captureAnalytics("session_started", {
        entry_point: "mobile_recorder",
        transcription_mode: "live_with_batch_fallback",
      });
      setPhase("recording");
    } catch (error) {
      try {
        stream.stop();
      } catch {}
      try {
        writerRef.current?.closeAndDiscardEmpty();
        if (writerRef.current && !writerRef.current.file.exists)
          await clearPendingCapture(sessionId);
      } catch (cleanupError) {
        captureOperationalError(cleanupError, {
          operation: "recording_start_cleanup",
        });
      }
      writerRef.current = null;
      continuationTranscriptIdRef.current = null;
      void liveRef.current?.stop();
      liveRef.current = null;
      await endMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_end",
        });
      });
      unregisterCapture();
      if (error instanceof RecordingResumeError) {
        if (activeRef.current)
          Alert.alert("Couldn’t resume recording", error.message);
        setPhase("saved");
        return;
      }
      if (isRecordingStartCancelled(error)) {
        setPhase("idle");
        return;
      }
      reportFailure("start_failed", error, "recording_start");
      captureAnalytics("session_start_failed", {
        failure_stage: "capture_start",
      });
      setPhase("error");
    }
  }, [
    registerCapture,
    reportFailure,
    sessionId,
    setPhase,
    stream,
    unregisterCapture,
  ]);

  const start = useCallback((): Promise<void> => {
    const currentOperation = startRef.current;
    if (currentOperation) return currentOperation;
    if (
      !["idle", "saved", "unavailable", "interrupted", "error"].includes(
        phaseRef.current,
      )
    ) {
      return Promise.resolve();
    }
    if (stopOperationRef.current || writerRef.current) return Promise.resolve();
    const operation = performStart();
    startRef.current = operation;
    const clearOperation = () => {
      if (startRef.current === operation) startRef.current = null;
    };
    void operation.then(clearOperation, clearOperation);
    return operation;
  }, [performStart]);

  useMountEffect(() => {
    activeRef.current = true;
    if (!enabled) return;
    void start();
  });

  useMountEffect(() => {
    const subscription = stream.addListener(
      "audioStreamStatus",
      ({ isStreaming }) => {
        if (
          !isStreaming &&
          (phaseRef.current === "starting" || phaseRef.current === "recording")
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
        phaseRef.current === "unavailable";
      previousState = nextState;
      if (returnedFromSettings) void start();
    });
    return () => subscription.remove();
  });

  const performStop = async (): Promise<StopResult> => {
    await startRef.current?.catch(() => {});
    if (
      !["recording", "save_error", "error", "interrupted"].includes(
        phaseRef.current,
      )
    ) {
      return "noop";
    }
    if (!writerRef.current) {
      await endMeetingRecordingActivity(sessionId).catch((activityError) => {
        captureOperationalError(activityError, {
          operation: "recording_live_activity_end",
        });
      });
      return "noop";
    }
    setPhase("saving");
    try {
      streamRef.current.stop();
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
        liveRef.current = null;
        unregisterCapture();
        setPhase("saved");
        return "saved";
      }
      writer.finalize();
      const continuation =
        writer.previousSizeBytes > 0
          ? {
              offsetBytes: writer.previousSizeBytes,
              offsetMs: Math.round(writer.previousDurationMs),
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
      });
      const liveComplete = await (live?.stop() ?? Promise.resolve(false));
      const hasNewWords = live?.hasWords ?? true;
      let transcriptionMode = liveComplete ? "live" : "batch_fallback";
      if (liveComplete) {
        await markSessionAudioTranscribed(sessionId, {
          scheduleSummary: hasNewWords,
        })
          .then(() => {
            if (hasNewWords) generateSummaryAfterTranscription(sessionId);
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
          transcription_requested: true,
          transcription_mode: transcriptionMode,
        };
        captureAnalytics("recording_completed", properties);
        captureAnalytics("session_completed", properties);
      }
      writerRef.current = null;
      continuationTranscriptIdRef.current = null;
      liveRef.current = null;
      unregisterCapture();
      if (transcriptionMode === "batch_fallback")
        void transcribeSession(sessionId);
      setFailure(null);
      setPhase("saved");
      return "saved";
    } catch (error) {
      reportFailure("save_failed", error, "recording_save");
      setPhase("save_error");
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
    if (
      writerRef.current &&
      ["save_error", "interrupted", "error"].includes(phaseRef.current)
    ) {
      return stop();
    }
    if (["unavailable", "interrupted", "error"].includes(phaseRef.current)) {
      await start();
    }
    return "noop";
  };

  stopRef.current = stop;
  useMountEffect(() => () => {
    activeRef.current = false;
    startGenerationRef.current += 1;
    void stopRef.current().then(unregisterCapture, unregisterCapture);
  });

  return {
    phase,
    failure,
    amplitude,
    durationMs,
    liveStatus,
    liveTranscript,
    start,
    stop,
    retry,
  };
}
