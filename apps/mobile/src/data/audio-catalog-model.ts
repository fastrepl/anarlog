export const PENDING_TRANSCRIPTION_CONTINUATION_PREFIX =
  "mobile_transcription_continuation:";

export type TranscriptionContinuation = {
  filename: string;
  offsetBytes: number;
  offsetMs: number;
  replaceTranscriptId?: string;
};

export function clearTranscriptionContinuationStatement(sessionId: string) {
  return {
    sql: "DELETE FROM app_settings WHERE id = ?",
    params: [`${PENDING_TRANSCRIPTION_CONTINUATION_PREFIX}${sessionId}`],
  };
}

export function parseTranscriptionContinuation(
  valueJson: string | null | undefined,
  expectedFilename: string,
): TranscriptionContinuation | null {
  if (!valueJson) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(valueJson);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object") return null;
  const record = parsed as Record<string, unknown>;
  if (
    record.filename !== expectedFilename ||
    typeof record.offsetBytes !== "number" ||
    !Number.isSafeInteger(record.offsetBytes) ||
    record.offsetBytes <= 44 ||
    typeof record.offsetMs !== "number" ||
    !Number.isFinite(record.offsetMs) ||
    record.offsetMs < 0
  ) {
    return null;
  }
  return {
    filename: record.filename,
    offsetBytes: record.offsetBytes,
    offsetMs: Math.round(record.offsetMs),
    ...(typeof record.replaceTranscriptId === "string" &&
    record.replaceTranscriptId !== ""
      ? { replaceTranscriptId: record.replaceTranscriptId }
      : {}),
  };
}

export type SessionAudioRow = {
  id: string;
  filename: string;
  content_type: string;
  size_bytes: number;
  sha256: string;
  transcript_status: string;
  untranscribed_audio: number;
  created_at: string;
  available_locally: number;
  local_relative_path: string;
  cloud_object_key: string;
  cloud_sync_enabled: number;
  upload_phase: string | null;
  upload_error: string;
};

export type SessionAudioDeliveryState =
  | "local"
  | "queued"
  | "uploading"
  | "synced"
  | "failed";

export type SessionAudio = {
  attachmentId: string;
  filename: string;
  contentType: string;
  sizeBytes: number;
  sha256: string;
  transcriptStatus: string;
  recordedWithoutTranscription: boolean;
  createdAt: string;
  availableLocally: boolean;
  localRelativePath: string | null;
  cloudObjectKey: string | null;
  deliveryState: SessionAudioDeliveryState;
  uploadPhase: string | null;
  uploadError: string | null;
};

export function mapSessionAudioRows(
  rows: SessionAudioRow[],
): SessionAudio | null {
  const row = rows[0];
  if (!row) return null;
  const availableLocally =
    row.available_locally === 1 && row.local_relative_path !== "";
  const cloudObjectKey = row.cloud_object_key || null;
  const deliveryState: SessionAudioDeliveryState = cloudObjectKey
    ? "synced"
    : row.cloud_sync_enabled === 0
      ? "local"
      : row.upload_phase === "failed"
        ? "failed"
        : ["preparing", "ready", "transferring", "finalizing"].includes(
              row.upload_phase ?? "",
            )
          ? "uploading"
          : "queued";
  return {
    attachmentId: row.id,
    filename: row.filename,
    contentType: row.content_type,
    sizeBytes: row.size_bytes,
    sha256: row.sha256,
    transcriptStatus: row.transcript_status,
    recordedWithoutTranscription: row.untranscribed_audio === 1,
    createdAt: row.created_at,
    availableLocally,
    localRelativePath: availableLocally ? row.local_relative_path : null,
    cloudObjectKey,
    deliveryState,
    uploadPhase: row.upload_phase,
    uploadError: row.upload_error || null,
  };
}
