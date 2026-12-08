import { Platform } from "react-native";

import type { ProviderLiveTranscriptionLike } from "@anlg/mobile-bridge";

import { decodeJwtPayload, deriveBillingInfo } from "@/auth/billing";
import { supabase } from "@/auth/client";
import { execute, executeTransaction } from "@/db";
import { captureAnalytics } from "@/lib/analytics";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";
import { id, nowIso } from "@/lib/ids";
import { hasAiRecipientConsent } from "@/settings/ai-consent-model";
import { readPreferences } from "@/settings/preferences";
import {
  applyTranscriptionPreferences,
  type Preferences,
} from "@/settings/preferences-model";
import {
  checkAiDataSharingConsent,
  getPrivacyPreferences,
  subscribePrivacyPreferences,
  usageDataHeaders,
} from "@/settings/privacy-store";
import { readProviderConfig, readProviderKey } from "@/settings/providers";
import { ON_DEVICE_TRANSCRIPTION_PROVIDER } from "@/settings/providers-model";
import { supportsLiveTranscription } from "@/settings/transcription-mode";

import { clearTranscriptionContinuationStatement } from "./audio-catalog-model";
import {
  parseHostedTranscriptionMessage,
  type LiveSpeakerHint,
  type LiveTranscriptWord,
} from "./live-transcription-model";
import {
  clearPendingSummaryStatement,
  pendingSummaryStatement,
} from "./summary-job";
import { sharedMicrophoneContextStatement } from "./transcript-model";

export type LiveTranscriptionStatus =
  | "connecting"
  | "live"
  | "fallback"
  | "local_only";

const MAX_QUEUED_AUDIO_BYTES = 320_000;
const MAX_SOCKET_BUFFERED_BYTES = 1_000_000;
const FINALIZE_TIMEOUT_MS = 3_000;
const KEEP_ALIVE_INTERVAL_MS = 5_000;

const TRANSCRIPT_TOMBSTONE_SQL = `
UPDATE transcripts
SET deleted_at = ?, updated_at = ?
WHERE session_id = ? AND deleted_at IS NULL
`;

const LIVE_TRANSCRIPT_INSERT_SQL = `
INSERT INTO transcripts (
  id, workspace_id, owner_user_id, session_id, source, provider,
  model, language, started_at_ms, ended_at_ms, audio_attachment_id,
  memo, words_json, speaker_hints_json, metadata_json, created_at,
  updated_at, deleted_at
)
SELECT ?, session.workspace_id, session.owner_user_id, session.id,
  'live_capture', ?, ?, '', ?, NULL, ?,
  COALESCE((
    SELECT note.body FROM session_documents AS note
    WHERE note.id = session.id AND note.kind = 'note' AND note.deleted_at IS NULL
  ), ''),
  ?, ?, '{}', ?, ?, NULL
FROM sessions AS session
WHERE session.id = ? AND session.deleted_at IS NULL
`;

const TRANSCRIPT_FINISH_SQL = `
UPDATE transcripts
SET words_json = ?, speaker_hints_json = ?, ended_at_ms = ?,
  content_revision = content_revision + 1, updated_at = ?
WHERE id = ? AND deleted_at IS NULL
`;

const LIVE_STATE_INSERT_SQL = `
INSERT OR IGNORE INTO transcript_live_state (
  transcript_id, next_sequence, updated_at
)
SELECT id, 0, ?
FROM transcripts
WHERE id = ? AND deleted_at IS NULL
`;

const LIVE_DELTA_INSERT_SQL = `
INSERT INTO transcript_live_deltas (
  id, transcript_id, sequence, delta_json, created_at
)
SELECT ?, transcript_id, next_sequence, ?, ?
FROM transcript_live_state
WHERE transcript_id = ?
`;

const LIVE_STATE_ADVANCE_SQL = `
UPDATE transcript_live_state
SET next_sequence = next_sequence + 1, updated_at = ?
WHERE transcript_id = ?
`;

const LIVE_STATE_DELETE_SQL = `
DELETE FROM transcript_live_state
WHERE transcript_id = ?
`;

const MARK_AUDIO_COMPLETE_SQL = `
UPDATE session_attachments
SET metadata_json = json_remove(
  json_set(
    CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END,
    '$.transcript_status', 'complete'
  ),
  '$.skip_auto_transcription'
), updated_at = ?
WHERE id = ? AND session_id = ? AND source_type = 'session_audio'
  AND source_id = 'primary' AND deleted_at IS NULL
  -- A live stream covers only its own capture, not audio recorded without transcription.
  AND COALESCE(json_extract(CASE WHEN json_valid(metadata_json) THEN metadata_json ELSE '{}' END, '$.untranscribed_audio'), 0) <> 1
`;

type NativeWebSocketConstructor = new (
  url: string,
  protocols?: string[] | null,
  options?: { headers?: Record<string, string> },
) => WebSocket;

function liveUrl(
  sampleRate: number,
  channels: number,
  preferences: Preferences,
): string {
  const url = new URL(`${env.apiUrl}/stt/listen`);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  url.searchParams.set("provider", "anarlog");
  url.searchParams.set("model", "cloud");
  url.searchParams.set("encoding", "linear16");
  url.searchParams.set("sample_rate", String(sampleRate));
  url.searchParams.set("channels", String(channels));
  return applyTranscriptionPreferences(url, preferences).toString();
}

export class SessionLiveTranscription {
  readonly transcriptId: string;
  private readonly sessionId: string;
  private readonly onUpdate: (update: {
    status: LiveTranscriptionStatus;
    text: string;
  }) => void;

  private provider = "anarlog";
  private model = "cloud";
  private native: ProviderLiveTranscriptionLike | null = null;
  private connectAbort = new AbortController();
  private socket: WebSocket | null = null;
  private status: LiveTranscriptionStatus = "connecting";
  private queuedAudio: ArrayBuffer[] = [];
  private queuedAudioBytes = 0;
  private wordsById = new Map<string, LiveTranscriptWord>();
  private hintsById = new Map<string, LiveSpeakerHint>();
  private segmentWordIds = new Map<string, string[]>();
  private inserted = false;
  private readonly startedAtMs: number;
  private readonly resuming: boolean;
  private writeChain = Promise.resolve();
  private stopping = false;
  private stopPromise: Promise<boolean> | null = null;
  private connectPromise: Promise<void>;
  private keepAliveTimer: ReturnType<typeof setInterval> | null = null;
  private trialEnd: number | null = null;
  private trialTimer: ReturnType<typeof setTimeout> | null = null;
  private unsubscribeAuth: (() => void) | null = null;
  private unsubscribePrivacy: (() => void) | null = null;
  private recipientKey: string | null = null;
  private finalizeResolve:
    | ((outcome: "acknowledged" | "closed" | "timeout") => void)
    | null = null;

  constructor(
    sessionId: string,
    sampleRate: number,
    channels: number,
    onUpdate: SessionLiveTranscription["onUpdate"],
    capture?: { startedAtMs: number; resuming: boolean; transcriptId?: string },
  ) {
    this.transcriptId = capture?.transcriptId ?? id();
    this.sessionId = sessionId;
    this.onUpdate = onUpdate;
    this.startedAtMs = Math.round(capture?.startedAtMs ?? Date.now());
    this.resuming = capture?.resuming ?? false;
    this.connectPromise = this.connect(sampleRate, channels);
  }

  get hasWords(): boolean {
    return this.inserted && this.wordsById.size > 0;
  }

  private setStatus(status: LiveTranscriptionStatus, text = "") {
    this.status = status;
    this.onUpdate({ status, text });
  }

  private async connect(sampleRate: number, channels: number) {
    try {
      const auth = await supabase?.auth.getSession();
      if (auth?.error) throw auth.error;
      const provider = await readProviderConfig(
        auth?.data.session?.user.id ?? null,
        "stt",
      );
      this.provider = provider.provider;
      this.model = provider.model;
      if (provider.provider === ON_DEVICE_TRANSCRIPTION_PROVIDER) {
        this.fallBack();
        return;
      }
      const { consented, recipient } = await checkAiDataSharingConsent(
        "stt",
        provider,
      );
      this.recipientKey = recipient.key;
      if (!consented) {
        this.fallBack();
        return;
      }
      const preferences = await readPreferences();
      const accountId = auth?.data.session?.user.id ?? null;
      if (this.stopping || this.status === "fallback") return;
      this.unsubscribePrivacy = subscribePrivacyPreferences(() => {
        if (
          !hasAiRecipientConsent(
            getPrivacyPreferences().aiConsentedRecipients,
            recipient.key,
          )
        ) {
          this.fallBack();
        }
      });
      if (
        !hasAiRecipientConsent(
          getPrivacyPreferences().aiConsentedRecipients,
          recipient.key,
        )
      ) {
        this.fallBack();
        return;
      }
      const subscription = supabase?.auth.onAuthStateChange(
        (_event, session) => {
          if ((session?.user.id ?? null) !== accountId) this.fallBack();
          else if (this.provider === "anarlog" && session)
            this.updateBilling(session.access_token);
        },
      );
      this.unsubscribeAuth = () =>
        subscription?.data.subscription.unsubscribe();
      const currentAuth = await supabase?.auth.getSession();
      if (currentAuth?.error) throw currentAuth.error;
      if ((currentAuth?.data.session?.user.id ?? null) !== accountId) {
        this.fallBack();
        return;
      }
      if (
        this.stopping ||
        this.connectAbort.signal.aborted ||
        !hasAiRecipientConsent(
          getPrivacyPreferences().aiConsentedRecipients,
          recipient.key,
        )
      ) {
        if (
          !hasAiRecipientConsent(
            getPrivacyPreferences().aiConsentedRecipients,
            recipient.key,
          )
        ) {
          this.fallBack();
        }
        return;
      }
      if (provider.provider !== "anarlog") {
        if (
          Platform.OS === "web" ||
          !supportsLiveTranscription(provider.provider, provider.model)
        ) {
          this.fallBack();
          return;
        }
        const apiKey = await readProviderKey(
          accountId,
          "stt",
          provider.provider,
        );
        if (
          !apiKey ||
          !hasAiRecipientConsent(
            getPrivacyPreferences().aiConsentedRecipients,
            recipient.key,
          )
        ) {
          this.fallBack();
          return;
        }
        const { startProviderLiveTranscription } =
          await import("@anlg/mobile-bridge");
        if (this.stopping || this.connectAbort.signal.aborted) return;
        const native = await startProviderLiveTranscription(
          JSON.stringify({
            provider: provider.provider,
            base_url: provider.baseUrl,
            api_key: apiKey,
            params: {
              model: provider.model,
              sample_rate: sampleRate,
              channels,
              languages: [
                ...new Set([
                  preferences.ai_language,
                  ...preferences.spoken_languages,
                ]),
              ],
              keywords: preferences.personalization_dictionary_terms,
            },
          }),
          {
            onMessage: (message) => this.handleMessage(message),
            onError: () =>
              this.fail(
                new Error("Live transcription connection failed"),
                "provider",
              ),
          },
          { signal: this.connectAbort.signal },
        );
        const stillConsented = hasAiRecipientConsent(
          getPrivacyPreferences().aiConsentedRecipients,
          recipient.key,
        );
        if (
          this.stopping ||
          this.connectAbort.signal.aborted ||
          !stillConsented
        ) {
          native.cancel();
          if (!stillConsented) this.fallBack();
          return;
        }
        this.native = native;
        this.setStatus("live");
        // Let native chunk the backlog once so frame tails do not consume extra queue slots.
        const queued = new Uint8Array(this.queuedAudioBytes);
        let offset = 0;
        for (const buffer of this.queuedAudio) {
          queued.set(new Uint8Array(buffer), offset);
          offset += buffer.byteLength;
        }
        this.queuedAudio = [];
        this.queuedAudioBytes = 0;
        if (queued.byteLength > 0) this.sendAudio(queued.buffer);
        return;
      }
      const token = currentAuth?.data.session?.access_token;
      if (!token) {
        this.fallBack();
        return;
      }
      this.updateBilling(token);
      const usageData = await usageDataHeaders();
      if (this.stopping || this.connectAbort.signal.aborted) return;

      const Socket = WebSocket as unknown as NativeWebSocketConstructor;
      const socket = new Socket(
        liveUrl(sampleRate, channels, preferences),
        null,
        {
          headers: { Authorization: `Bearer ${token}`, ...usageData },
        },
      );
      socket.binaryType = "arraybuffer";
      socket.onopen = () => {
        const stillConsented = hasAiRecipientConsent(
          getPrivacyPreferences().aiConsentedRecipients,
          recipient.key,
        );
        if (
          !this.checkTrial() ||
          this.stopping ||
          this.status === "fallback" ||
          !stillConsented
        ) {
          if (!stillConsented) {
            this.fallBack();
          } else {
            socket.close();
          }
          return;
        }
        this.setStatus("live");
        for (const buffer of this.queuedAudio) socket.send(buffer);
        this.queuedAudio = [];
        this.queuedAudioBytes = 0;
        this.keepAliveTimer = setInterval(() => {
          if (this.checkTrial() && socket.readyState === WebSocket.OPEN) {
            socket.send(JSON.stringify({ type: "KeepAlive" }));
          }
        }, KEEP_ALIVE_INTERVAL_MS);
      };
      socket.onmessage = (event) => {
        if (typeof event.data !== "string") return;
        this.handleMessage(event.data);
      };
      socket.onerror = () => {
        this.fail(new Error("Live transcription socket failed"), "socket");
      };
      socket.onclose = () => {
        this.clearKeepAlive();
        this.finalizeResolve?.("closed");
        if (!this.stopping && this.status !== "fallback") {
          this.fail(
            new Error("Live transcription socket closed unexpectedly"),
            "socket_closed",
          );
        } else if (!this.stopping) {
          this.clearPrivacySubscription();
        }
      };
      this.socket = socket;
    } catch {
      if (this.stopping || this.connectAbort.signal.aborted) return;
      this.fail(new Error("Live transcription could not connect"), "connect");
    }
  }

  sendAudio(buffer: ArrayBuffer) {
    if (!this.checkTrial() || this.status === "fallback" || this.stopping)
      return;
    if (this.native) {
      try {
        this.native.sendAudio(buffer);
      } catch {
        this.fail(
          new Error("Live transcription upload fell behind"),
          "backpressure",
        );
      }
      return;
    }
    const socket = this.socket;
    if (socket?.readyState === WebSocket.OPEN) {
      if (socket.bufferedAmount > MAX_SOCKET_BUFFERED_BYTES) {
        this.fail(
          new Error("Live transcription upload fell behind"),
          "backpressure",
        );
        return;
      }
      socket.send(buffer);
      return;
    }

    if (this.queuedAudioBytes + buffer.byteLength > MAX_QUEUED_AUDIO_BYTES) {
      this.fail(new Error("Live transcription connection timed out"), "queue");
      return;
    }
    const copy = buffer.slice(0);
    this.queuedAudio.push(copy);
    this.queuedAudioBytes += copy.byteLength;
  }

  private handleMessage(message: string) {
    if (this.status === "fallback") return;
    for (const event of parseHostedTranscriptionMessage(
      message,
      this.transcriptId,
      this.provider,
    )) {
      if (event.type === "error") {
        this.fail(new Error(event.message), "response");
        return;
      }
      if (event.type === "terminal" || event.type === "finalized") {
        this.finalizeResolve?.("acknowledged");
        continue;
      }
      if (event.type === "partial") {
        this.onUpdate({ status: this.status, text: event.text });
        continue;
      }

      const replacedIds = this.segmentWordIds.get(event.segmentId) ?? [];
      for (const wordId of replacedIds) {
        this.wordsById.delete(wordId);
        this.hintsById.delete(`${wordId}:speaker`);
      }
      this.segmentWordIds.set(
        event.segmentId,
        event.words.map((word) => word.id),
      );
      for (const word of event.words) this.wordsById.set(word.id, word);
      for (const hint of event.hints) this.hintsById.set(hint.id, hint);
      this.onUpdate({ status: this.status, text: "" });
      this.persistDelta(event.words, replacedIds);
    }
  }

  private persistDelta(
    deltaWords: LiveTranscriptWord[],
    replacedIds: string[],
  ) {
    const words = [...this.wordsById.values()].sort(
      (a, b) => a.start_ms - b.start_ms || a.end_ms - b.end_ms,
    );
    const hints = [...this.hintsById.values()];
    const deltaJson = JSON.stringify({
      new_words: deltaWords,
      replaced_ids: replacedIds,
      partials: [],
    });
    this.writeChain = this.writeChain
      .then(async () => {
        const now = nowIso();
        if (!this.inserted) {
          const results = await executeTransaction([
            ...(!this.resuming
              ? [
                  {
                    sql: TRANSCRIPT_TOMBSTONE_SQL,
                    params: [now, now, this.sessionId],
                  },
                ]
              : []),
            {
              sql: LIVE_TRANSCRIPT_INSERT_SQL,
              params: [
                this.transcriptId,
                this.provider,
                this.model,
                this.startedAtMs,
                `session-audio:${this.sessionId}`,
                JSON.stringify(words),
                JSON.stringify(hints),
                now,
                now,
                this.sessionId,
              ],
            },
            {
              sql: LIVE_STATE_INSERT_SQL,
              params: [now, this.transcriptId],
            },
          ]);
          const [inserted = 0, stateInserted = 0] = results.slice(-2);
          if (inserted !== 1 || stateInserted !== 1) {
            throw new Error("Live transcript could not be initialized");
          }
          this.inserted = true;
          return;
        }
        const [deltaInserted = 0, stateAdvanced = 0] = await executeTransaction(
          [
            {
              sql: LIVE_DELTA_INSERT_SQL,
              params: [id(), deltaJson, now, this.transcriptId],
            },
            {
              sql: LIVE_STATE_ADVANCE_SQL,
              params: [now, this.transcriptId],
            },
          ],
        );
        if (deltaInserted !== 1 || stateAdvanced !== 1) {
          throw new Error("Live transcript delta could not be saved");
        }
      })
      .then(() => {})
      .catch((error) => this.fail(error, "persist"));
  }

  private checkTrial() {
    if (this.trialEnd === null || Date.now() < this.trialEnd) return true;
    this.fallBack();
    return false;
  }

  private updateBilling(token: string) {
    const billing = deriveBillingInfo(decodeJwtPayload(token));
    if (!billing.isPro) {
      this.fallBack();
      return;
    }
    if (this.trialTimer) clearTimeout(this.trialTimer);
    this.trialEnd = billing.isTrialing ? billing.trialEnd!.getTime() : null;
    this.trialTimer =
      this.trialEnd === null
        ? null
        : setTimeout(
            () => this.checkTrial(),
            Math.min(Math.max(0, this.trialEnd - Date.now()), 2_147_483_647),
          );
  }

  private fallBack() {
    if (this.status === "fallback") return;
    this.setStatus("fallback");
    this.clearKeepAlive();
    this.clearPrivacySubscription();
    this.queuedAudio = [];
    this.queuedAudioBytes = 0;
    this.finalizeResolve?.("closed");
    this.socket?.close();
    this.connectAbort.abort();
    this.native?.cancel();
    this.native = null;
  }

  private fail(error: unknown, stage: string) {
    if (this.status === "fallback") return;
    this.fallBack();
    captureOperationalError(error, {
      operation: "transcription_live",
      tags: { mode: "live", stage },
    });
    captureAnalytics("transcription_failed", {
      mode: "live",
      entry_point: "mobile_audio",
      failure_stage: stage,
    });
  }

  stop(): Promise<boolean> {
    if (this.stopPromise) return this.stopPromise;
    this.stopPromise = this.performStop();
    return this.stopPromise;
  }

  private async performStop(): Promise<boolean> {
    this.stopping = true;
    if (!this.native) this.connectAbort.abort();
    await this.connectPromise;
    this.clearKeepAlive();
    const socket = this.socket;
    let finalized = false;
    try {
      if (
        this.recipientKey &&
        !hasAiRecipientConsent(
          getPrivacyPreferences().aiConsentedRecipients,
          this.recipientKey,
        )
      ) {
        this.fallBack();
      }
      if (this.native && this.status !== "fallback") {
        const native = this.native;
        const completed = await native.finish();
        native.cancel();
        if (this.native === native) {
          this.native = null;
        }
        if (this.status !== "live") {
          finalized = false;
        } else if (!completed) {
          this.fail(
            new Error("Live transcription could not finish"),
            "finalize",
          );
        } else {
          finalized = true;
        }
      } else if (
        socket?.readyState === WebSocket.OPEN &&
        this.status === "live"
      ) {
        let timer: ReturnType<typeof setTimeout> | undefined;
        let outcome: "acknowledged" | "closed" | "timeout";
        try {
          const finalizeWait = new Promise<
            "acknowledged" | "closed" | "timeout"
          >((resolve) => {
            this.finalizeResolve = resolve;
            timer = setTimeout(() => resolve("timeout"), FINALIZE_TIMEOUT_MS);
          });
          socket.send(JSON.stringify({ type: "Finalize" }));
          outcome = await finalizeWait;
        } finally {
          clearTimeout(timer);
          this.finalizeResolve = null;
        }
        if (this.status === "live" && socket.readyState === WebSocket.OPEN) {
          socket.send(JSON.stringify({ type: "CloseStream" }));
          socket.close();
        } else if (socket.readyState === WebSocket.OPEN) {
          socket.close();
        }
        // Only treat a wordless resumed stream as complete when the provider
        // explicitly acknowledged finalization; timeouts and unacknowledged
        // closes must fall back to batch transcription.
        finalized = this.status === "live" && outcome === "acknowledged";
      } else {
        socket?.close();
      }
    } catch (error) {
      this.fail(error, "finalize");
      try {
        socket?.close();
      } catch {}
    } finally {
      this.clearPrivacySubscription();
    }
    await this.writeChain;
    if (this.inserted) {
      const words = [...this.wordsById.values()].sort(
        (a, b) => a.start_ms - b.start_ms || a.end_ms - b.end_ms,
      );
      const hints = [...this.hintsById.values()];
      const durationMs = words.reduce(
        (end, word) => Math.max(end, word.end_ms),
        0,
      );
      const [finished = 0] = await executeTransaction([
        {
          sql: TRANSCRIPT_FINISH_SQL,
          params: [
            JSON.stringify(words),
            JSON.stringify(hints),
            Math.round(this.startedAtMs + durationMs),
            nowIso(),
            this.transcriptId,
          ],
        },
        {
          sql: LIVE_STATE_DELETE_SQL,
          params: [this.transcriptId],
        },
        sharedMicrophoneContextStatement(
          this.sessionId,
          this.startedAtMs,
          durationMs,
          nowIso(),
        ),
      ]).catch((error) => {
        this.fail(error, "finish");
        return [];
      });
      if (finished !== 1) {
        this.fail(
          new Error("Live transcript could not be finalized"),
          "finish",
        );
      }
    }
    const hasWords = this.inserted && this.wordsById.size > 0;
    const silentResumedContinuation =
      this.resuming && finalized && !this.inserted && this.wordsById.size === 0;
    const complete =
      this.status === "live" && (hasWords || silentResumedContinuation);
    if (complete && hasWords) {
      captureAnalytics("transcription_completed", {
        mode: "live",
        entry_point: "mobile_audio",
      });
    }
    return complete;
  }

  private clearKeepAlive() {
    if (this.keepAliveTimer) clearInterval(this.keepAliveTimer);
    this.keepAliveTimer = null;
    if (this.trialTimer) clearTimeout(this.trialTimer);
    this.trialTimer = null;
    this.unsubscribeAuth?.();
    this.unsubscribeAuth = null;
  }

  private clearPrivacySubscription() {
    this.unsubscribePrivacy?.();
    this.unsubscribePrivacy = null;
  }
}

export async function markSessionAudioTranscribed(
  sessionId: string,
  options?: { scheduleSummary?: boolean },
): Promise<void> {
  const scheduleSummary = options?.scheduleSummary ?? true;
  await executeTransaction([
    {
      sql: MARK_AUDIO_COMPLETE_SQL,
      params: [nowIso(), `session-audio:${sessionId}`, sessionId],
    },
    clearTranscriptionContinuationStatement(sessionId),
    scheduleSummary
      ? pendingSummaryStatement(sessionId)
      : clearPendingSummaryStatement(sessionId),
  ]);
}
