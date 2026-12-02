import { WAV_HEADER_BYTES } from "@/audio/pcm-wav";
import { SessionWavWriter } from "@/audio/session-wav-writer";
import {
  parseTranscriptionContinuation,
  PENDING_TRANSCRIPTION_CONTINUATION_PREFIX,
} from "@/data/audio-catalog-model";
import { isSessionTranscribing } from "@/data/transcribe";
import { execute } from "@/db";

export class RecordingResumeError extends Error {}

export type TranscribedAudioOffset = {
  offsetBytes: number;
  offsetMs: number;
};

export async function prepareSessionRecording(
  sessionId: string,
  options?: { localOnly?: boolean },
) {
  const localOnly = options?.localOnly === true;
  const [session] = await execute<{
    pending_filename: string | null;
    has_transcript: number;
  }>(
    `SELECT (SELECT json_extract(value_json, '$.filename') FROM app_settings WHERE id = 'mobile_capture_pending:' || sessions.id) AS pending_filename,
    EXISTS (SELECT 1 FROM transcripts WHERE session_id = sessions.id AND deleted_at IS NULL) AS has_transcript
    FROM sessions WHERE id = ? AND deleted_at IS NULL`,
    [sessionId],
  );
  if (!session)
    throw new RecordingResumeError("This note is no longer available.");
  if (session.pending_filename)
    throw new RecordingResumeError(
      "Reopen the app to recover the interrupted recording before resuming.",
    );
  if (isSessionTranscribing(sessionId))
    throw new RecordingResumeError(
      "Wait for transcription to finish before resuming.",
    );
  const [audio] = await execute<{
    relative_path: string | null;
    transcript_status: string | null;
    skip_auto_transcription: number;
    capture_started_at_ms: number | null;
    continuation_json: string | null;
  }>(
    `SELECT local.relative_path,
    json_extract(audio.metadata_json, '$.transcript_status') AS transcript_status,
    COALESCE(json_extract(audio.metadata_json, '$.skip_auto_transcription'), 0) AS skip_auto_transcription,
    COALESCE(json_extract(audio.metadata_json, '$.capture_started_at_ms'),
      (SELECT MIN(started_at_ms) FROM transcripts WHERE session_id = audio.session_id AND deleted_at IS NULL)) AS capture_started_at_ms,
    (
      SELECT value_json
      FROM app_settings
      WHERE id = '${PENDING_TRANSCRIPTION_CONTINUATION_PREFIX}' || audio.session_id
    ) AS continuation_json
    FROM session_attachments AS audio
    LEFT JOIN attachment_local_state AS local ON local.attachment_id = audio.id AND local.availability = 'present'
    WHERE audio.session_id = ? AND audio.source_type = 'session_audio' AND audio.source_id = 'primary' AND audio.deleted_at IS NULL`,
    [sessionId],
  );
  const audioIsLocalOnly = audio?.skip_auto_transcription === 1;
  if (audio) {
    if (!audio.relative_path) {
      throw new RecordingResumeError(
        "Download the recording and finish its transcription before resuming.",
      );
    }
    if (
      audio.transcript_status !== "complete" &&
      (!localOnly || !audioIsLocalOnly)
    ) {
      throw new RecordingResumeError(
        audioIsLocalOnly
          ? "Transcribe this recording first, or resume recording locally."
          : "Download the recording and finish its transcription before resuming.",
      );
    }
  }
  if (session.has_transcript && !audio)
    throw new RecordingResumeError(
      "The original recording is needed to resume this note.",
    );
  if (audio && !Number.isFinite(audio.capture_started_at_ms))
    throw new RecordingResumeError(
      "This recording has no capture time and cannot be resumed.",
    );
  try {
    const writer = await SessionWavWriter.open(
      sessionId,
      audio?.relative_path ?? undefined,
    );
    let transcribedOffset: TranscribedAudioOffset | null = null;
    if (audio) {
      if (audio.transcript_status === "complete") {
        if (writer.previousSizeBytes > WAV_HEADER_BYTES) {
          transcribedOffset = {
            offsetBytes: writer.previousSizeBytes,
            offsetMs: Math.round(writer.previousDurationMs),
          };
        }
      } else if (audio.relative_path) {
        const existingContinuation = parseTranscriptionContinuation(
          audio.continuation_json,
          audio.relative_path,
        );
        if (
          existingContinuation &&
          existingContinuation.offsetBytes <= writer.previousSizeBytes &&
          (existingContinuation.offsetBytes - WAV_HEADER_BYTES) % 2 === 0
        ) {
          transcribedOffset = {
            offsetBytes: existingContinuation.offsetBytes,
            offsetMs: existingContinuation.offsetMs,
          };
        }
      }
    }
    return {
      writer,
      startedAtMs: Math.round(audio?.capture_started_at_ms ?? Date.now()),
      transcribedOffset,
    };
  } catch (error) {
    if (audio)
      throw new RecordingResumeError(
        error instanceof Error
          ? error.message
          : "This recording cannot be resumed.",
      );
    throw error;
  }
}
