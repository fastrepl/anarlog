import { endMobileCapture } from "@/audio/capture-lifecycle";
import { isOnDeviceTranscriptionAvailable } from "@/data/on-device-transcription";
import { captureOperationalError } from "@/lib/error-reporting";
import {
  requestAiDataSharingConsent,
  resolveActiveAiRecipients,
  type AiConsentDecision,
} from "@/settings/ai-consent";
import { readProviderConfig } from "@/settings/providers";
import {
  activeTranscriptionConfig,
  ON_DEVICE_TRANSCRIPTION_PROVIDER,
} from "@/settings/providers-model";

export type NoteAutoListenMode = "prompt" | "local" | "without_summaries";

export function parseAutoListenParam(
  listen?: string,
): NoteAutoListenMode | undefined {
  if (listen === "local") return "local";
  if (listen === "stt") return "without_summaries";
  if (listen === "1") return "prompt";
  return undefined;
}

export function autoListenParamForDecision(
  decision: AiConsentDecision,
): "1" | "local" | "stt" | null {
  if (decision === "allowed") return "1";
  if (decision === "local_only") return "local";
  if (decision === "without_summaries") return "stt";
  return null;
}

export type RecordingStartResolution =
  | { start: true; localOnly: boolean; skipAutoSummary: boolean }
  | { start: false };

export async function resolveRecordingStart({
  mode = "prompt",
  accountId,
  hasPro,
  bypass,
}: {
  mode?: NoteAutoListenMode;
  accountId: string | null;
  hasPro?: boolean;
  bypass?: boolean;
}): Promise<RecordingStartResolution> {
  if (mode === "local") {
    return { start: true, localOnly: true, skipAutoSummary: true };
  }
  const transcription = await resolveActiveAiRecipients(accountId, ["stt"], {
    hasPro,
    bypass,
  });
  if (
    transcription.length === 0 &&
    activeTranscriptionConfig(await readProviderConfig(accountId, "stt"), {
      canUseAnarlog: Boolean(hasPro || bypass),
      onDeviceAvailable: isOnDeviceTranscriptionAvailable(),
    }).provider !== ON_DEVICE_TRANSCRIPTION_PROVIDER
  ) {
    return {
      start: true,
      localOnly: true,
      skipAutoSummary: mode === "without_summaries",
    };
  }
  const decision = await requestAiDataSharingConsent({
    accountId,
    kinds: mode === "without_summaries" ? ["stt"] : ["stt", "llm"],
    entryPoint: "recording",
    hasPro,
    bypass,
  });
  if (decision === "allowed") {
    return {
      start: true,
      localOnly: false,
      skipAutoSummary: mode === "without_summaries",
    };
  }
  if (decision === "without_summaries") {
    return { start: true, localOnly: false, skipAutoSummary: true };
  }
  if (decision === "local_only") {
    return { start: true, localOnly: true, skipAutoSummary: true };
  }
  return { start: false };
}

export async function runRecordingConsentStart({
  sessionId,
  mode = "prompt",
  releaseCaptureIfUnstarted = false,
  accountId,
  hasPro,
  bypass,
  isMounted,
  onStart,
}: {
  sessionId: string;
  mode?: NoteAutoListenMode;
  releaseCaptureIfUnstarted?: boolean;
  accountId: string | null;
  hasPro?: boolean;
  bypass?: boolean;
  isMounted: () => boolean;
  onStart: (options: { localOnly: boolean; skipAutoSummary: boolean }) => void;
}): Promise<boolean> {
  let started = false;
  try {
    const outcome = await resolveRecordingStart({
      mode,
      accountId,
      hasPro,
      bypass,
    });
    if (!outcome.start || !isMounted()) return false;
    onStart({
      localOnly: outcome.localOnly,
      skipAutoSummary: outcome.skipAutoSummary,
    });
    started = true;
    return true;
  } catch (error) {
    captureOperationalError(error, {
      operation: "recording_ai_consent",
    });
    return false;
  } finally {
    if (releaseCaptureIfUnstarted && !started) {
      endMobileCapture(sessionId);
    }
  }
}
