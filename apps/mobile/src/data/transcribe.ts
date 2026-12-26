import { File, FileMode, Paths } from "expo-file-system";
import { fetch } from "expo/fetch";
import { useSyncExternalStore } from "react";
import { AppState, Platform } from "react-native";

import type { TransactionStatement } from "@anlg/db-runtime";

import { audioDurationSeconds } from "@/audio/audio-duration";
import { retainSessionAudioReader } from "@/audio/audio-file-readers";
import { isMobileSessionCaptureActive } from "@/audio/capture-lifecycle";
import { recoverableWav, WAV_HEADER_BYTES, wavHeader } from "@/audio/pcm-wav";
import { ProRequiredError } from "@/auth/billing";
import { supabase } from "@/auth/client";
import { ACCOUNT_SCOPE_CTE, visibleToAccount } from "@/data/account-scope";
import { execute, executeTransaction } from "@/db";
import { captureAnalytics } from "@/lib/analytics";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";
import { id, nowIso } from "@/lib/ids";
import {
  AiConsentRequiredError,
  hasAiRecipientConsent,
  type AiConsentRecipient,
} from "@/settings/ai-consent-model";
import { readPreferences } from "@/settings/preferences";
import {
  applyTranscriptionPreferences,
  type Preferences,
} from "@/settings/preferences-model";
import {
  assertAiDataSharingConsent,
  getPrivacyPreferences,
  subscribePrivacyPreferences,
  usageDataHeaders,
} from "@/settings/privacy-store";
import { resolveProvider } from "@/settings/providers";
import {
  normalizeTranscriptionResponse,
  ON_DEVICE_TRANSCRIPTION_PROVIDER,
  type ProviderConfig,
} from "@/settings/providers-model";
import {
  batchTranscriptionModel,
  maxRecordingSeconds,
} from "@/settings/transcription-mode";

import {
  clearTranscriptionContinuationStatement,
  parseTranscriptionContinuation,
  PENDING_TRANSCRIPTION_CONTINUATION_PREFIX,
  type TranscriptionContinuation,
} from "./audio-catalog-model";
import {
  finishOnDeviceTranscription,
  transcribeOnDevice,
} from "./on-device-transcription";
import { requestProviderTranscription } from "./provider-transcription";
import { generateSummaryAfterTranscription } from "./summarize";
import {
  clearPendingSummaryStatement,
  pendingSummaryStatement,
} from "./summary-job";
import { TranscriptionAdmission } from "./transcription-admission";
import {
  assertBoundedTranscriptionResponse,
  boundedSyntheticTokens,
  MAX_TRANSCRIPTION_AUDIO_BYTES,
  MAX_TRANSCRIPTION_RESPONSE_BYTES,
  MAX_TRANSCRIPTION_WORDS,
  readBoundedTranscriptionResponse,
} from "./transcription-response";

export type TranscriptionState = "idle" | "running" | "failed";

const SETUP_FAILURES = [
  "on_device_unavailable",
  "on_device_language_unsupported",
  "on_device_assets_missing",
  "recording_too_long_for_model",
] as const;

export type TranscriptionSetupFailure = (typeof SETUP_FAILURES)[number];

const PERMANENT_FAILURES = [
  "audio_missing",
  "audio_too_large",
  "stt_response_too_large",
  "stt_live_only",
  "on_device_unavailable",
  "recording_too_long_for_model",
];

type TranscriptionJob = {
  status:
    | { state: "idle" | "running"; setupFailure?: undefined }
    | { state: "failed"; setupFailure: TranscriptionSetupFailure | null };
  task?: Promise<void>;
  retryBlocked?: boolean;
  stoppedOnDevice?: boolean;
  languageBlock?: string;
};

type TranscriptionJobEvent =
  | { type: "admitted"; task: Promise<void>; manual?: boolean }
  | { type: "cleared" | "completed" | "settled" }
  | { type: "language_unsupported"; language: string }
  | { type: "failed"; code: string };

const jobs = new Map<string, TranscriptionJob>();
const listeners = new Set<() => void>();
const MAX_RETAINED_FAILED_STATES = 100;
const transcriptionAdmission = new TranscriptionAdmission(2, 32);

export function isSessionTranscribing(sessionId: string): boolean {
  return jobs.get(sessionId)?.task !== undefined;
}

export function nextTranscriptionJob(
  job: TranscriptionJob = { status: { state: "idle" } },
  event: TranscriptionJobEvent,
): TranscriptionJob | null {
  switch (event.type) {
    case "admitted":
      return {
        ...job,
        status: { state: "running" },
        task: event.task,
        ...(event.manual && { retryBlocked: false }),
      };
    case "cleared":
      return retainedJob({ ...job, status: { state: "idle" } });
    case "completed":
      return { status: { state: "idle" }, task: job.task };
    case "settled":
      return retainedJob({ ...job, task: undefined });
    case "language_unsupported":
      return { ...job, languageBlock: event.language };
    case "failed":
      return {
        ...job,
        status: {
          state: "failed",
          setupFailure:
            SETUP_FAILURES.find((code) => code === event.code) ?? null,
        },
        retryBlocked:
          job.retryBlocked || PERMANENT_FAILURES.includes(event.code),
        stoppedOnDevice:
          job.stoppedOnDevice || event.code === "on_device_cancelled",
      };
  }
}

function retainedJob(job: TranscriptionJob): TranscriptionJob | null {
  const { status, task, retryBlocked, stoppedOnDevice, languageBlock } = job;
  const blocked = retryBlocked || stoppedOnDevice || languageBlock;
  return status.state === "idle" && !task && !blocked ? null : job;
}

function dispatch(sessionId: string, event: TranscriptionJobEvent) {
  const job = jobs.get(sessionId);
  const next = nextTranscriptionJob(job, event);
  if (next?.status !== job?.status) jobs.delete(sessionId);
  if (next) jobs.set(sessionId, next);
  if (["admitted", "cleared", "failed"].includes(event.type))
    for (const listener of listeners) listener();
  if (event.type !== "failed") return;
  for (const [failedSessionId] of [...jobs]
    .filter(([, failed]) => failed.status.state === "failed")
    .slice(0, -MAX_RETAINED_FAILED_STATES))
    dispatch(failedSessionId, { type: "cleared" });
}

export function useTranscriptionState(sessionId: string): TranscriptionState {
  return useSyncExternalStore(
    (onChange) => {
      listeners.add(onChange);
      return () => listeners.delete(onChange);
    },
    () => jobs.get(sessionId)?.status.state ?? "idle",
  );
}

export function getTranscriptionSetupFailure(
  sessionId: string,
): TranscriptionSetupFailure | null {
  return jobs.get(sessionId)?.status.setupFailure ?? null;
}

export function useTranscriptionSetupFailure(
  sessionId: string,
): TranscriptionSetupFailure | null {
  return useSyncExternalStore(
    (onChange) => {
      listeners.add(onChange);
      return () => listeners.delete(onChange);
    },
    () => getTranscriptionSetupFailure(sessionId),
  );
}

const PENDING_AUDIO_SQL = `
SELECT
  attachment.content_type,
  attachment.size_bytes,
  COALESCE(json_extract(attachment.metadata_json, '$.capture_started_at_ms'),
    (SELECT MIN(started_at_ms) FROM transcripts WHERE audio_attachment_id = attachment.id),
    CAST((julianday(attachment.created_at) - 2440587.5) * 86400000 AS INTEGER)) AS capture_started_at_ms,
  COALESCE(json_extract(attachment.metadata_json, '$.skip_auto_transcription'), 0) AS skip_auto_transcription,
  COALESCE(json_extract(attachment.metadata_json, '$.skip_auto_summary'), 0) AS skip_auto_summary,
  local_state.relative_path AS local_relative_path,
  (
    SELECT value_json
    FROM app_settings
    WHERE id = '${PENDING_TRANSCRIPTION_CONTINUATION_PREFIX}' || attachment.session_id
  ) AS continuation_json
FROM session_attachments AS attachment
JOIN attachment_local_state AS local_state
  ON local_state.attachment_id = attachment.id
 AND local_state.availability = 'present'
WHERE attachment.session_id = ?
  AND attachment.source_type = 'session_audio'
  AND attachment.deleted_at IS NULL
  AND (? = 1 OR COALESCE(json_extract(attachment.metadata_json, '$.transcript_status'), '') <> 'complete')
  -- Audio a desktop recorded without transcription waits for that desktop.
  AND COALESCE(json_extract(CASE WHEN json_valid(attachment.metadata_json) THEN attachment.metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) <> 1
LIMIT 1
`;

const PENDING_TRANSCRIPTION_RETRY_SQL = `
WITH ${ACCOUNT_SCOPE_CTE}
SELECT attachment.session_id
FROM session_attachments AS attachment
JOIN sessions AS session ON session.id = attachment.session_id
JOIN attachment_local_state AS local_state
  ON local_state.attachment_id = attachment.id
 AND local_state.availability = 'present'
LEFT JOIN app_settings AS continuation
  ON continuation.id = '${PENDING_TRANSCRIPTION_CONTINUATION_PREFIX}' || attachment.session_id
WHERE attachment.source_type = 'session_audio'
  AND attachment.deleted_at IS NULL
  AND ${visibleToAccount("session")}
  AND attachment.size_bytes > 0
  AND (
    attachment.size_bytes <= ?
    OR (
      json_valid(continuation.value_json)
      AND json_extract(continuation.value_json, '$.filename') = local_state.relative_path
      AND typeof(json_extract(continuation.value_json, '$.offsetBytes')) = 'integer'
      AND json_extract(continuation.value_json, '$.offsetBytes') > ${WAV_HEADER_BYTES}
      AND typeof(json_extract(continuation.value_json, '$.offsetMs')) IN ('integer', 'real')
      AND json_extract(continuation.value_json, '$.offsetMs') >= 0
      AND attachment.size_bytes - json_extract(continuation.value_json, '$.offsetBytes') + ${WAV_HEADER_BYTES} <= ?
    )
  )
  AND COALESCE(json_extract(attachment.metadata_json, '$.transcript_status'), '') <> 'complete'
  AND COALESCE(json_extract(attachment.metadata_json, '$.skip_auto_transcription'), 0) <> 1
  AND COALESCE(json_extract(CASE WHEN json_valid(attachment.metadata_json) THEN attachment.metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) <> 1
  AND attachment.session_id NOT IN (SELECT value FROM json_each(?))
ORDER BY attachment.updated_at, attachment.id
LIMIT 8
`;

const TRANSCRIPT_TOMBSTONE_SQL = `
UPDATE transcripts
SET deleted_at = ?, updated_at = ?
WHERE session_id = ? AND deleted_at IS NULL
`;

const TRANSCRIPT_TOMBSTONE_BY_ID_SQL = `
UPDATE transcripts
SET deleted_at = ?, updated_at = ?
WHERE id = ? AND session_id = ? AND deleted_at IS NULL
`;

const TRANSCRIPT_TOMBSTONE_UNFINISHED_CONTINUATION_SQL = `
UPDATE transcripts
SET deleted_at = ?, updated_at = ?
WHERE session_id = ?
  AND source = 'live_capture'
  AND started_at_ms >= ?
  AND ended_at_ms IS NULL
  AND deleted_at IS NULL
`;

const TRANSCRIPT_INSERT_SQL = `
INSERT INTO transcripts (
  id, workspace_id, owner_user_id, session_id, source, provider,
  model, language, started_at_ms, ended_at_ms, audio_attachment_id,
  memo, words_json, speaker_hints_json, metadata_json, created_at,
  updated_at, deleted_at
)
SELECT ?, session.workspace_id, session.owner_user_id, session.id,
  'batch_transcription', ?, ?, ?, ?, NULL, '',
  COALESCE((
    SELECT note.body FROM session_documents AS note
    WHERE note.id = session.id AND note.kind = 'note' AND note.deleted_at IS NULL
  ), ''),
  ?, ?, '{}', ?, ?, NULL
FROM sessions AS session
WHERE session.id = ? AND session.deleted_at IS NULL
`;

const CLEAR_SKIP_AUTO_TRANSCRIPTION_SQL = `
UPDATE session_attachments
SET
  metadata_json = json_remove(
    CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END,
    '$.skip_auto_transcription'
  ),
  updated_at = ?
WHERE id = ? AND session_id = ? AND source_type = 'session_audio'
  AND source_id = 'primary' AND deleted_at IS NULL
`;

const MARK_COMPLETE_SQL = `
UPDATE session_attachments
SET
  metadata_json = json_remove(
    json_set(
      CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END,
      '$.transcript_status',
      'complete'
    ),
    '$.skip_auto_transcription'
  ),
  updated_at = ?
WHERE id = ? AND session_id = ? AND source_type = 'session_audio'
  AND source_id = 'primary' AND deleted_at IS NULL
`;

const LEFT_TO_DESKTOP_GUARD_SQL = `
UPDATE session_attachments
SET updated_at = updated_at
WHERE id = ? AND deleted_at IS NULL
  AND COALESCE(json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) = 1
`;

const LEFT_TO_DESKTOP_SQL = `
SELECT 1 AS flagged
FROM session_attachments
WHERE id = ? AND deleted_at IS NULL
  AND COALESCE(json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) = 1
`;

async function persistTranscriptionResult(
  sessionId: string,
  statements: TransactionStatement[],
): Promise<boolean> {
  const attachmentId = `session-audio:${sessionId}`;
  try {
    await executeTransaction([
      {
        sql: LEFT_TO_DESKTOP_GUARD_SQL,
        params: [attachmentId],
        expectedRowsAffected: 0,
      },
      ...statements,
    ]);
    return true;
  } catch (error) {
    const flagged = await execute(LEFT_TO_DESKTOP_SQL, [attachmentId]).catch(
      () => [],
    );
    if (flagged.length > 0) return false;
    throw withTranscriptionStage(error, "persist");
  }
}

type BatchWord = {
  word?: unknown;
  start?: unknown;
  end?: unknown;
  channel?: unknown;
  speaker?: unknown;
  punctuated_word?: unknown;
};

type WordRecord = {
  id: string;
  text: string;
  start_ms: number;
  end_ms: number;
  channel: number;
  metadata?: string;
};

type HintRecord = {
  id: string;
  word_id: string;
  type: "provider_speaker_index";
  value: string;
};

const SYNTHETIC_TEXT_WORD_MS = 400;

function syntheticWords(
  transcript: string,
  channel: number,
  remainingWords: number,
): WordRecord[] {
  const tokens = boundedSyntheticTokens(transcript, remainingWords);
  const durationMs = tokens.length * SYNTHETIC_TEXT_WORD_MS;
  return tokens.map((token, index) => ({
    id: id(),
    text: token,
    start_ms: Math.round((index / tokens.length) * durationMs),
    end_ms: Math.round(((index + 1) / tokens.length) * durationMs),
    channel,
  }));
}

function mapBatchResponse(
  payload: unknown,
  provider: string,
): {
  words: WordRecord[];
  hints: HintRecord[];
  explicitNoSpeech: boolean;
} {
  const response = payload as {
    results?: {
      channels?: {
        alternatives?: { transcript?: unknown; words?: BatchWord[] }[];
      }[];
    };
    metadata?: {
      timing_source?: string;
      timing_segments_by_channel?: { start: number; source: string }[][];
    };
  };
  const channels = response?.results?.channels ?? [];
  const timing = provider === "scaleway" ? response?.metadata : undefined;

  const words: WordRecord[] = [];
  const hints: HintRecord[] = [];
  let explicitNoSpeech = channels.length > 0;
  channels.forEach((channel, channelIndex) => {
    const alternative = channel?.alternatives?.[0];
    if (!alternative) {
      explicitNoSpeech = false;
      return;
    }
    const channelWordCount = words.length;
    const segments = timing?.timing_segments_by_channel?.[channelIndex] ?? [];
    let segment = 0;
    let source = timing?.timing_source;
    for (const word of alternative.words ?? []) {
      if (typeof word?.word !== "string" || word.word.trim() === "") {
        throw transcriptionFailure(
          "Invalid transcription response",
          "response",
        );
      }
      if (words.length >= MAX_TRANSCRIPTION_WORDS) {
        throw transcriptionFailure(
          "STT response has too many words",
          "response",
          { code: "stt_response_too_large" },
        );
      }
      const wordId = id();
      const wordChannel =
        typeof word.channel === "number" && Number.isFinite(word.channel)
          ? word.channel
          : channelIndex;
      const start =
        typeof word.start === "number" && Number.isFinite(word.start)
          ? word.start
          : 0;
      while (segment < segments.length && segments[segment]!.start <= start)
        source = segments[segment++]!.source;
      words.push({
        id: wordId,
        text:
          typeof word.punctuated_word === "string" &&
          word.punctuated_word.trim() !== ""
            ? word.punctuated_word
            : word.word,
        start_ms: Math.round(start * 1000),
        end_ms: Math.round(
          (typeof word.end === "number" && Number.isFinite(word.end)
            ? word.end
            : 0) * 1000,
        ),
        channel: wordChannel,
        metadata: source ? JSON.stringify({ timing: { source } }) : undefined,
      });
      if (typeof word.speaker === "number" && Number.isFinite(word.speaker)) {
        hints.push({
          id: id(),
          word_id: wordId,
          type: "provider_speaker_index",
          value: JSON.stringify({
            provider,
            channel: wordChannel,
            speaker_index: word.speaker,
          }),
        });
      }
    }
    if (
      words.length === channelWordCount &&
      typeof alternative.transcript === "string" &&
      alternative.transcript.trim() !== ""
    ) {
      words.push(
        ...syntheticWords(
          alternative.transcript,
          channelIndex,
          MAX_TRANSCRIPTION_WORDS - words.length,
        ),
      );
    }
    if (
      typeof alternative.transcript !== "string" ||
      alternative.transcript.trim() !== "" ||
      (alternative.words !== undefined && alternative.words.length > 0)
    ) {
      explicitNoSpeech = false;
    }
  });
  return { words, hints, explicitNoSpeech };
}

const REQUEST_TIMEOUT_BASE_MS = 60_000;
const REQUEST_TIMEOUT_MAX_MS = 900_000;
const UPLOAD_MS_PER_KIB = 8;
const PROCESSING_MS_PER_KIB = 8;
type TranscriptionStage =
  | "auth"
  | "load_audio"
  | "persist"
  | "request"
  | "response";

function transcriptionFailure(
  message: string,
  stage: TranscriptionStage,
  details?: { code?: string; status?: number },
) {
  return Object.assign(new Error(message), { stage, ...details });
}

function withTranscriptionStage(
  error: unknown,
  stage: TranscriptionStage,
): unknown {
  if (error && typeof error === "object") {
    try {
      Object.defineProperty(error, "stage", {
        configurable: true,
        value: stage,
      });
      return error;
    } catch {}
  }
  return transcriptionFailure("Transcription failed", stage);
}

function transcriptionStage(error: unknown): TranscriptionStage | "unknown" {
  if (!error || typeof error !== "object") return "unknown";
  const stage = (error as { stage?: unknown }).stage;
  return ["auth", "load_audio", "persist", "request", "response"].includes(
    String(stage),
  )
    ? (stage as TranscriptionStage)
    : "unknown";
}

function errorCode(error: unknown): string {
  if (!error || typeof error !== "object") return "";
  return String((error as { code?: unknown }).code ?? "");
}

function requestTimeoutMs(sizeBytes: number): number {
  const kib = sizeBytes / 1024;
  return Math.min(
    REQUEST_TIMEOUT_BASE_MS +
      Math.round(kib * (UPLOAD_MS_PER_KIB + PROCESSING_MS_PER_KIB)),
    REQUEST_TIMEOUT_MAX_MS,
  );
}

async function requestTranscription(
  file: File,
  contentType: string,
  token: string | undefined,
  timeoutMs: number,
  provider: ProviderConfig & { apiKey: string },
  preferences: Preferences,
  recipient: AiConsentRecipient,
): Promise<{ status: number; body: string }> {
  const url = applyTranscriptionPreferences(
    new URL(
      `${env.apiUrl}/stt/listen?provider=anarlog&max_response_bytes=${MAX_TRANSCRIPTION_RESPONSE_BYTES}`,
    ),
    preferences,
  ).toString();
  const headers = {
    "Content-Type": contentType,
    ...(token ? { Authorization: `Bearer ${token}` } : {}),
    ...(await usageDataHeaders()),
  };
  const controller = new AbortController();
  let revoked = false;
  const abortIfRevoked = () => {
    if (
      !hasAiRecipientConsent(
        getPrivacyPreferences().aiConsentedRecipients,
        recipient.key,
      )
    ) {
      revoked = true;
      if (!controller.signal.aborted) {
        controller.abort(new AiConsentRequiredError(recipient));
      }
      return true;
    }
    return false;
  };
  const unsubscribePrivacy = subscribePrivacyPreferences(abortIfRevoked);
  if (abortIfRevoked()) {
    unsubscribePrivacy();
    throw new AiConsentRequiredError(recipient);
  }
  const timer = setTimeout(
    () => controller.abort(new Error("stt timeout")),
    timeoutMs,
  );
  try {
    let outcome: { status: number; body: string };
    if (provider.provider !== "anarlog") {
      outcome = await requestProviderTranscription(
        file,
        contentType,
        provider,
        preferences,
        controller.signal,
      );
    } else if (Platform.OS === "web") {
      const response = await fetch(url, {
        method: "POST",
        headers,
        body: file,
        signal: controller.signal,
        redirect: "error",
      });
      if (revoked) {
        await response.body?.cancel().catch(() => {});
        throw new AiConsentRequiredError(recipient);
      }
      outcome = {
        status: response.status,
        body: await readBoundedTranscriptionResponse(response),
      };
    } else {
      const result = await file.upload(url, {
        httpMethod: "POST",
        headers,
        signal: controller.signal,
      });
      if (revoked) throw new AiConsentRequiredError(recipient);
      const contentLength =
        Object.entries(result.headers).find(
          ([name]) => name.toLowerCase() === "content-length",
        )?.[1] ?? null;
      assertBoundedTranscriptionResponse(result.body, contentLength);
      outcome = { status: result.status, body: result.body };
    }
    if (revoked) throw new AiConsentRequiredError(recipient);
    return outcome;
  } catch (error) {
    if (revoked) throw new AiConsentRequiredError(recipient);
    throw error;
  } finally {
    clearTimeout(timer);
    unsubscribePrivacy();
  }
}

const CONTINUATION_SLICE_CHUNK_BYTES = 64 * 1024;

export type TranscribeSessionOptions = {
  replaceAll?: boolean;
  automatic?: boolean;
};

function sliceContinuationWav(
  sessionId: string,
  source: File,
  continuation: TranscriptionContinuation,
): { file: File; sizeBytes: number; offsetMs: number } | { empty: true } {
  const reader = source.open(FileMode.ReadOnly);
  let sliceFile: File | null = null;
  try {
    reader.offset = 0;
    const format = recoverableWav(
      reader.readBytes(WAV_HEADER_BYTES),
      source.size,
    );
    if (!format) {
      throw transcriptionFailure(
        "Resumed recording header could not be read",
        "load_audio",
        { code: "audio_missing" },
      );
    }
    const blockAlign = format.channels * 2;
    if (
      continuation.offsetBytes < WAV_HEADER_BYTES ||
      (continuation.offsetBytes - WAV_HEADER_BYTES) % blockAlign !== 0
    ) {
      throw transcriptionFailure(
        "Resumed recording boundary is invalid",
        "load_audio",
        { code: "audio_missing" },
      );
    }
    const validTotalBytes = WAV_HEADER_BYTES + format.dataBytes;
    const appendedBytes = validTotalBytes - continuation.offsetBytes;
    if (appendedBytes <= 0) return { empty: true };
    const sliceSizeBytes = WAV_HEADER_BYTES + appendedBytes;
    if (sliceSizeBytes > MAX_TRANSCRIPTION_AUDIO_BYTES) {
      throw transcriptionFailure("Audio file is too large", "load_audio", {
        code: "audio_too_large",
      });
    }
    const offsetMs =
      Number.isFinite(continuation.offsetMs) && continuation.offsetMs >= 0
        ? Math.round(continuation.offsetMs)
        : Math.round(
            ((continuation.offsetBytes - WAV_HEADER_BYTES) * 1_000) /
              (format.sampleRate * blockAlign),
          );

    sliceFile = new File(
      Paths.document,
      "sessions",
      sessionId,
      `audio-continuation-${id()}.wav`,
    );
    sliceFile.create({ overwrite: true });
    const writer = sliceFile.open(FileMode.ReadWrite);
    try {
      writer.writeBytes(
        wavHeader(appendedBytes, format.sampleRate, format.channels),
      );
      reader.offset = continuation.offsetBytes;
      let remaining = appendedBytes;
      while (remaining > 0) {
        const chunk = reader.readBytes(
          Math.min(CONTINUATION_SLICE_CHUNK_BYTES, remaining),
        );
        if (chunk.byteLength === 0) {
          throw transcriptionFailure(
            "Unexpected end of resumed recording",
            "load_audio",
            { code: "audio_missing" },
          );
        }
        writer.writeBytes(chunk);
        remaining -= chunk.byteLength;
      }
    } finally {
      writer.close();
    }
    return { file: sliceFile, sizeBytes: sliceSizeBytes, offsetMs };
  } catch (error) {
    if (sliceFile?.exists) {
      try {
        sliceFile.delete();
      } catch {}
    }
    throw withTranscriptionStage(error, "load_audio");
  } finally {
    reader.close();
  }
}

async function runTranscription(
  sessionId: string,
  options?: TranscribeSessionOptions,
): Promise<boolean> {
  const replaceAll = options?.replaceAll === true;
  const automatic = options?.automatic === true;
  if (
    automatic &&
    jobs.get(sessionId)?.stoppedOnDevice &&
    AppState.currentState !== "active"
  )
    return false;
  const rows = await execute<{
    content_type: string;
    size_bytes: number;
    local_relative_path: string;
    capture_started_at_ms: number | null;
    skip_auto_transcription?: number | boolean | null;
    skip_auto_summary?: number | boolean | null;
    continuation_json?: string | null;
  }>(PENDING_AUDIO_SQL, [sessionId, replaceAll ? 1 : 0]);
  const audio = rows[0];
  if (!audio) return false;
  const skipAutoTranscription =
    audio.skip_auto_transcription === 1 ||
    audio.skip_auto_transcription === true;
  const skipAutoSummary =
    audio.skip_auto_summary === 1 || audio.skip_auto_summary === true;
  if (automatic && skipAutoTranscription) return false;

  const file = new File(
    Paths.document,
    "sessions",
    sessionId,
    audio.local_relative_path,
  );
  if (!file.exists) {
    throw transcriptionFailure("Audio file missing", "load_audio", {
      code: "audio_missing",
    });
  }
  const startedAtMs = Math.round(audio.capture_started_at_ms ?? Date.now());
  const continuation = replaceAll
    ? null
    : parseTranscriptionContinuation(
        audio.continuation_json,
        audio.local_relative_path,
      );

  let uploadFile = file;
  let temporarySlice: File | null = null;
  let sizeBytes = Math.max(audio.size_bytes, file.size);
  let transcriptStartedAtMs = startedAtMs;
  let provider: ProviderConfig & { apiKey: string };
  let preferences: Preferences;
  let response: { status: number; body: string } | null = null;
  let payload: unknown;
  const releaseReader = retainSessionAudioReader(
    sessionId,
    audio.local_relative_path,
  );
  try {
    if (continuation) {
      const sliced = sliceContinuationWav(sessionId, file, continuation);
      if ("empty" in sliced) {
        const now = nowIso();
        return persistTranscriptionResult(sessionId, [
          {
            sql: MARK_COMPLETE_SQL,
            params: [now, `session-audio:${sessionId}`, sessionId] as unknown[],
          },
          clearTranscriptionContinuationStatement(sessionId),
        ]);
      }
      uploadFile = sliced.file;
      temporarySlice = sliced.file;
      sizeBytes = sliced.sizeBytes;
      transcriptStartedAtMs = Math.round(startedAtMs + sliced.offsetMs);
    } else if (sizeBytes > MAX_TRANSCRIPTION_AUDIO_BYTES) {
      throw transcriptionFailure("Audio file is too large", "load_audio", {
        code: "audio_too_large",
      });
    }

    const selected = await resolveProvider("stt");
    const recipient =
      selected.provider === ON_DEVICE_TRANSCRIPTION_PROVIDER
        ? null
        : await assertAiDataSharingConsent("stt", selected);
    const consentRevoked = () =>
      recipient !== null &&
      !hasAiRecipientConsent(
        getPrivacyPreferences().aiConsentedRecipients,
        recipient.key,
      );
    const model = batchTranscriptionModel(selected.provider, selected.model);
    if (!model)
      throw transcriptionFailure(
        "This provider only transcribes live. Choose another provider to transcribe this saved recording.",
        "request",
        { code: "stt_live_only" },
      );
    provider = { ...selected, model };
    preferences = await readPreferences();
    if (recipient && consentRevoked()) {
      throw new AiConsentRequiredError(recipient);
    }
    if (!automatic && skipAutoTranscription) {
      await executeTransaction([
        {
          sql: CLEAR_SKIP_AUTO_TRANSCRIPTION_SQL,
          params: [
            nowIso(),
            `session-audio:${sessionId}`,
            sessionId,
          ] as unknown[],
        },
      ]).catch((error) => {
        throw withTranscriptionStage(error, "persist");
      });
      if (recipient && consentRevoked()) {
        throw new AiConsentRequiredError(recipient);
      }
    }
    const maxSeconds = maxRecordingSeconds(provider.provider, model);
    if (maxSeconds !== null) {
      const seconds = await audioDurationSeconds(uploadFile).catch((error) => {
        throw withTranscriptionStage(error, "load_audio");
      });
      const pending = await execute(PENDING_AUDIO_SQL, [
        sessionId,
        replaceAll ? 1 : 0,
      ]);
      if (pending.length === 0) return false;
      if (seconds === null || seconds > maxSeconds)
        throw transcriptionFailure(
          "This recording is too long for the selected model",
          "load_audio",
          { code: "recording_too_long_for_model" },
        );
    }
    if (!recipient) {
      const language = preferences.ai_language;
      payload = await transcribeOnDevice(
        uploadFile.uri,
        language,
        sessionId,
      ).catch((error) => {
        if (errorCode(error) === "on_device_language_unsupported")
          dispatch(sessionId, { type: "language_unsupported", language });
        throw withTranscriptionStage(error, "request");
      });
    } else {
      const token =
        provider.provider === "anarlog" ? provider.apiKey : undefined;
      response = await requestTranscription(
        uploadFile,
        continuation
          ? "audio/wav"
          : audio.content_type || "application/octet-stream",
        token,
        requestTimeoutMs(sizeBytes),
        provider,
        preferences,
        recipient,
      ).catch((error) => {
        if (error instanceof AiConsentRequiredError) throw error;
        throw withTranscriptionStage(error, "request");
      });
    }
  } finally {
    releaseReader();
    if (temporarySlice?.exists) {
      try {
        temporarySlice.delete();
      } catch {}
    }
  }
  if (response) {
    if (response.status < 200 || response.status >= 300) {
      if (response.status === 413) {
        throw transcriptionFailure("STT response is too large", "response", {
          code: "stt_response_too_large",
          status: response.status,
        });
      }
      throw transcriptionFailure("STT request failed", "response", {
        code: "stt_http_error",
        status: response.status,
      });
    }
    try {
      payload = normalizeTranscriptionResponse(
        provider.provider,
        JSON.parse(response.body),
      );
    } catch (error) {
      throw withTranscriptionStage(error, "response");
    }
    response.body = "";
  }
  const { words, hints, explicitNoSpeech } = mapBatchResponse(
    payload,
    provider.provider,
  );
  payload = null;
  if (words.length === 0) {
    if (continuation && explicitNoSpeech) {
      const now = nowIso();
      return persistTranscriptionResult(sessionId, [
        {
          sql: MARK_COMPLETE_SQL,
          params: [now, `session-audio:${sessionId}`, sessionId] as unknown[],
        },
        clearTranscriptionContinuationStatement(sessionId),
      ]);
    }
    throw transcriptionFailure("STT returned no words", "response", {
      code: "stt_empty_result",
    });
  }
  const now = nowIso();
  const attachmentId = `session-audio:${sessionId}`;
  const wordsJson = JSON.stringify(words);
  words.length = 0;
  const hintsJson = JSON.stringify(hints);
  hints.length = 0;
  const replaceStatements = continuation
    ? continuation.replaceTranscriptId
      ? [
          {
            sql: TRANSCRIPT_TOMBSTONE_BY_ID_SQL,
            params: [
              now,
              now,
              continuation.replaceTranscriptId,
              sessionId,
            ] as unknown[],
          },
        ]
      : [
          {
            sql: TRANSCRIPT_TOMBSTONE_UNFINISHED_CONTINUATION_SQL,
            params: [now, now, sessionId, transcriptStartedAtMs] as unknown[],
          },
        ]
    : [
        {
          sql: TRANSCRIPT_TOMBSTONE_SQL,
          params: [now, now, sessionId] as unknown[],
        },
      ];
  const scheduleSummary = !skipAutoSummary;
  const persisted = await persistTranscriptionResult(sessionId, [
    ...replaceStatements,
    {
      sql: TRANSCRIPT_INSERT_SQL,
      params: [
        id(),
        provider.provider,
        provider.model,
        preferences.ai_language,
        transcriptStartedAtMs,
        wordsJson,
        hintsJson,
        now,
        now,
        sessionId,
      ] as unknown[],
    },
    {
      sql: MARK_COMPLETE_SQL,
      params: [now, attachmentId, sessionId] as unknown[],
    },
    clearTranscriptionContinuationStatement(sessionId),
    scheduleSummary
      ? pendingSummaryStatement(sessionId)
      : clearPendingSummaryStatement(sessionId),
  ]);
  if (!persisted) return false;
  if (scheduleSummary) {
    generateSummaryAfterTranscription(sessionId);
  }
  return true;
}

export function transcribeSession(
  sessionId: string,
  options?: TranscribeSessionOptions,
): Promise<void> {
  const existing = jobs.get(sessionId)?.task;
  if (existing) return existing;
  if (isMobileSessionCaptureActive(sessionId)) return Promise.resolve();

  const admitted = transcriptionAdmission.schedule(() =>
    runTranscription(sessionId, options)
      .then((completed) => {
        if (!completed) return dispatch(sessionId, { type: "cleared" });
        captureAnalytics("transcription_completed", {
          mode: "batch",
          entry_point: "mobile_audio",
        });
        dispatch(sessionId, { type: "completed" });
      })
      .catch((error: unknown) => {
        if (
          error instanceof ProRequiredError ||
          error instanceof AiConsentRequiredError
        )
          return dispatch(sessionId, { type: "cleared" });
        const code = errorCode(error);
        if ([...SETUP_FAILURES, "on_device_cancelled"].some((c) => c === code))
          return dispatch(sessionId, { type: "failed", code });
        captureOperationalError(error, {
          operation: "transcription_batch",
          tags: {
            mode: "batch",
            stage: transcriptionStage(error),
          },
        });
        captureAnalytics("transcription_failed", {
          mode: "batch",
          entry_point: "mobile_audio",
          failure_stage: "transcription",
        });
        dispatch(sessionId, { type: "failed", code });
      }),
  );
  if (!admitted) {
    const error = transcriptionFailure(
      "Too many transcriptions are already queued",
      "request",
      { code: "stt_admission_full" },
    );
    captureOperationalError(error, {
      operation: "transcription_batch",
      tags: { mode: "batch", stage: "request" },
    });
    dispatch(sessionId, { type: "failed", code: "stt_admission_full" });
    return Promise.resolve();
  }

  const task = admitted.finally(() => {
    dispatch(sessionId, { type: "settled" });
    finishOnDeviceTranscription(sessionId);
  });
  dispatch(sessionId, {
    type: "admitted",
    task,
    manual: options?.automatic !== true,
  });
  return task;
}

export async function retryPendingOnDeviceTranscriptions(): Promise<void> {
  const provider = await resolveProvider("stt").catch(() => null);
  if (provider?.provider !== ON_DEVICE_TRANSCRIPTION_PROVIDER) return;
  await retryPendingTranscriptions();
}

let pendingRetryPass: Promise<void> | null = null;
let retryRequested = false;

export function retryPendingTranscriptions(): Promise<void> {
  retryRequested = true;
  pendingRetryPass ??= runRetryPasses();
  return pendingRetryPass;
}

async function runRetryPasses(): Promise<void> {
  while (retryRequested) {
    retryRequested = false;
    await retryPendingPass().catch((error) => {
      captureOperationalError(error, {
        operation: "transcription_retry_pending",
        level: "warning",
      });
    });
  }
  pendingRetryPass = null;
}

async function retryPendingPass(): Promise<void> {
  const attempted = new Set<string>();
  for (;;) {
    const preferences = await readPreferences();
    const languageBlocked = [...jobs].flatMap(([sessionId, job]) =>
      job.languageBlock === preferences.ai_language ? [sessionId] : [],
    );
    const onDevice =
      languageBlocked.length > 0 &&
      (await resolveProvider("stt").catch(() => null))?.provider ===
        ON_DEVICE_TRANSCRIPTION_PROVIDER;
    const auth = await supabase?.auth.getSession();
    if (auth?.error) throw auth.error;
    const rows = await execute<{ session_id: string }>(
      PENDING_TRANSCRIPTION_RETRY_SQL,
      [
        auth?.data.session?.user.id ?? null,
        MAX_TRANSCRIPTION_AUDIO_BYTES,
        MAX_TRANSCRIPTION_AUDIO_BYTES,
        JSON.stringify([
          ...attempted,
          ...[...jobs.keys()].filter((id) => jobs.get(id)?.retryBlocked),
          ...(onDevice ? languageBlocked : []),
        ]),
      ],
    );
    if (rows.length === 0) return;
    await Promise.all(
      rows.map(({ session_id }) => {
        if (!jobs.get(session_id)?.task) attempted.add(session_id);
        return transcribeSession(session_id, { automatic: true });
      }),
    );
  }
}
