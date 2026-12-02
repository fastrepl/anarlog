import { File, FileMode, Paths } from "expo-file-system";

import { isMobileSessionCaptureActive } from "@/audio/capture-lifecycle";
import {
  recoverableWav,
  WAV_HEADER_BYTES,
  wavHeader,
  type RecoverableWav,
} from "@/audio/pcm-wav";
import { catalogSessionAudio, clearPendingCapture } from "@/data/audio-catalog";
import { retireAllSupersededSessionAudio } from "@/data/session-audio-retirement";
import { transcribeSession } from "@/data/transcribe";
import { execute } from "@/db";
import { captureAnalytics } from "@/lib/analytics";
import { captureOperationalError } from "@/lib/error-reporting";
import { id } from "@/lib/ids";
import { clearStaleMeetingRecordingActivities } from "@/live-activity/meeting-recording-activity";

const COPY_CHUNK_BYTES = 64 * 1024;

const RECOVERY_CANDIDATES_SQL = `
SELECT session.id, json_extract(pending.value_json, '$.filename') AS pending_filename,
  json_extract(pending.value_json, '$.previousSizeBytes') AS previous_size_bytes,
  json_extract(pending.value_json, '$.previousDurationMs') AS previous_duration_ms,
  json_extract(pending.value_json, '$.transcribedOffsetBytes') AS transcribed_offset_bytes,
  json_extract(pending.value_json, '$.transcribedOffsetMs') AS transcribed_offset_ms,
  json_extract(pending.value_json, '$.continuationTranscriptId') AS continuation_transcript_id,
  COALESCE(json_extract(pending.value_json, '$.localOnly'), 0) AS local_only,
  COALESCE(json_extract(pending.value_json, '$.skipAutoSummary'), 0) AS skip_auto_summary
FROM sessions AS session
LEFT JOIN app_settings AS pending ON pending.id = 'mobile_capture_pending:' || session.id
WHERE session.deleted_at IS NULL
  AND (
    ? IS NULL
    OR session.owner_user_id = ?
    OR session.owner_user_id = (
      SELECT json_extract(value_json, '$.workspace_id')
      FROM app_settings
      WHERE id = 'cloudsync_workspace_binding'
    )
    OR session.owner_user_id IS NULL
    OR session.owner_user_id = '00000000-0000-0000-0000-000000000000'
  )
  AND (pending.id IS NOT NULL OR NOT EXISTS (
    SELECT 1
    FROM session_attachments AS attachment
    WHERE attachment.session_id = session.id
      AND attachment.source_type = 'session_audio'
      AND attachment.source_id = 'primary'
      AND attachment.deleted_at IS NULL
  ))
`;

void clearStaleMeetingRecordingActivities().catch((error) => {
  captureOperationalError(error, {
    operation: "recording_live_activity_cleanup",
  });
});

async function repairInterruptedWav(
  sessionId: string,
  file: File,
  previousSizeBytes: number,
): Promise<
  | {
      status: "repaired";
      format: RecoverableWav;
      filename: string;
      file: File;
      replacedSource: boolean;
    }
  | { status: "unchanged" | "invalid" }
> {
  if (
    !file.exists ||
    file.size < WAV_HEADER_BYTES + 2 ||
    (previousSizeBytes > 0 && file.size <= previousSizeBytes)
  ) {
    return { status: "unchanged" };
  }

  let format: RecoverableWav | null;
  const reader = file.open(FileMode.ReadOnly);
  try {
    reader.offset = 0;
    format = recoverableWav(reader.readBytes(WAV_HEADER_BYTES), file.size);
  } finally {
    reader.close();
  }
  if (!format) return { status: "invalid" };
  // Compare complete PCM frames, not raw file size, so a partial-frame
  // crash on a resumed WAV does not re-transcribe unchanged audio.
  if (
    previousSizeBytes > 0 &&
    WAV_HEADER_BYTES + format.dataBytes <= previousSizeBytes
  ) {
    return { status: "unchanged" };
  }

  const header = wavHeader(
    format.dataBytes,
    format.sampleRate,
    format.channels,
  );
  const expectedSizeBytes = WAV_HEADER_BYTES + format.dataBytes;
  if (file.size === expectedSizeBytes) {
    const handle = file.open(FileMode.ReadWrite);
    try {
      handle.offset = 0;
      handle.writeBytes(header);
    } finally {
      handle.close();
    }
    return {
      status: "repaired",
      format,
      filename: file.name,
      file,
      replacedSource: false,
    };
  }

  // Write the frame-aligned WAV to a distinct final filename instead of
  // overwriting the interrupted source in place: Expo's overwrite move removes
  // the destination before moving on iOS, which can lose the recording if
  // interrupted or if the move fails.
  const repairedFilename = `audio-recovered-${id()}.wav`;
  const repairedFile = new File(
    Paths.document,
    "sessions",
    sessionId,
    repairedFilename,
  );
  try {
    repairedFile.create({ overwrite: true });
    const src = file.open(FileMode.ReadOnly);
    const dst = repairedFile.open(FileMode.ReadWrite);
    try {
      dst.writeBytes(header);
      src.offset = WAV_HEADER_BYTES;
      let remaining = format.dataBytes;
      while (remaining > 0) {
        const chunk = src.readBytes(Math.min(COPY_CHUNK_BYTES, remaining));
        if (chunk.byteLength === 0) {
          throw new Error("Unexpected EOF while trimming interrupted WAV");
        }
        dst.writeBytes(chunk);
        remaining -= chunk.byteLength;
      }
    } finally {
      try {
        dst.close();
      } finally {
        src.close();
      }
    }
    return {
      status: "repaired",
      format,
      filename: repairedFilename,
      file: repairedFile,
      replacedSource: true,
    };
  } catch (error) {
    if (repairedFile.exists) {
      try {
        repairedFile.delete();
      } catch {}
    }
    throw error;
  }
}

export async function recoverInterruptedRecordings(
  accountUserId: string | null,
): Promise<number> {
  const sessions = await execute<{
    id: string;
    pending_filename: string | null;
    previous_size_bytes: number | null;
    previous_duration_ms: number | null;
    transcribed_offset_bytes: number | null;
    transcribed_offset_ms: number | null;
    continuation_transcript_id: string | null;
    local_only: number | boolean | null;
    skip_auto_summary: number | boolean | null;
  }>(RECOVERY_CANDIDATES_SQL, [accountUserId, accountUserId]);
  let recoveredCount = 0;
  const autoTranscribeSessionIds: string[] = [];

  for (const session of sessions) {
    if (isMobileSessionCaptureActive(session.id)) continue;
    const filename = session.pending_filename ?? "audio.wav";
    if (
      filename !== "audio.wav" &&
      !/^audio-resume-[0-9a-f-]+\.wav$/.test(filename)
    )
      continue;
    const file = new File(Paths.document, "sessions", session.id, filename);
    const previousSizeBytes =
      typeof session.previous_size_bytes === "number" &&
      session.previous_size_bytes > 0
        ? session.previous_size_bytes
        : 0;
    const localOnly = session.local_only === 1 || session.local_only === true;
    const skipAutoSummary =
      localOnly ||
      session.skip_auto_summary === 1 ||
      session.skip_auto_summary === true;
    let repairedOutput: File | null = null;
    try {
      const result = await repairInterruptedWav(
        session.id,
        file,
        previousSizeBytes,
      );
      if (result.status !== "repaired") {
        if (result.status === "unchanged" && session.pending_filename) {
          if (file.exists) file.delete();
          await clearPendingCapture(session.id);
        }
        continue;
      }
      if (result.replacedSource) {
        repairedOutput = result.file;
      }
      const hasExplicitTranscribedOffset =
        typeof session.transcribed_offset_bytes === "number" &&
        Number.isSafeInteger(session.transcribed_offset_bytes) &&
        session.transcribed_offset_bytes >= 0;
      const continuationOffsetBytes = hasExplicitTranscribedOffset
        ? session.transcribed_offset_bytes!
        : previousSizeBytes;
      const continuationOffsetMs = hasExplicitTranscribedOffset
        ? session.transcribed_offset_ms
        : session.previous_duration_ms;
      const continuation =
        continuationOffsetBytes > WAV_HEADER_BYTES
          ? {
              offsetBytes: continuationOffsetBytes,
              offsetMs:
                typeof continuationOffsetMs === "number" &&
                Number.isFinite(continuationOffsetMs) &&
                continuationOffsetMs >= 0
                  ? Math.round(continuationOffsetMs)
                  : Math.round(
                      ((continuationOffsetBytes - WAV_HEADER_BYTES) * 1_000) /
                        (result.format.sampleRate * result.format.channels * 2),
                    ),
              ...(typeof session.continuation_transcript_id === "string" &&
              session.continuation_transcript_id !== ""
                ? { replaceTranscriptId: session.continuation_transcript_id }
                : {}),
            }
          : undefined;
      await catalogSessionAudio(session.id, {
        source: "recording",
        filename: result.filename,
        contentType: "audio/wav",
        ...(continuation ? { continuation } : {}),
        ...(result.replacedSource ? { retireFilename: filename } : {}),
        ...(localOnly ? { skipAutoTranscription: true } : {}),
        ...(skipAutoSummary ? { skipAutoSummary: true } : {}),
      });
      repairedOutput = null;
      recoveredCount += 1;
      if (!localOnly) {
        autoTranscribeSessionIds.push(session.id);
      }
    } catch (error) {
      if (repairedOutput?.exists) {
        try {
          repairedOutput.delete();
        } catch {}
      }
      captureOperationalError(error, {
        operation: "recording_recovery",
        level: "warning",
        tags: { stage: "repair_or_catalog" },
      });
    }
  }

  await retireAllSupersededSessionAudio().catch((error) => {
    captureOperationalError(error, {
      operation: "recording_recovery",
      level: "warning",
      tags: { stage: "retire_superseded" },
    });
  });

  if (recoveredCount > 0) {
    captureAnalytics("recording_recovered", {
      recording_count: recoveredCount,
    });
    for (const sessionId of autoTranscribeSessionIds) {
      void transcribeSession(sessionId, { automatic: true });
    }
  }
  return recoveredCount;
}
