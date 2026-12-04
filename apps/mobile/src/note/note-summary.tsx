import { useMutation, useQuery } from "@tanstack/react-query";
import { useRouter } from "expo-router";
import { useRef } from "react";
import { ScrollView, Text, View } from "react-native";

import { proLocked } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { MarkdownView } from "@/components/markdown-view";
import { RemoteAudioCard } from "@/components/remote-audio-card";
import { Button } from "@/components/ui/button";
import { Spacing, Typography } from "@/constants/theme";
import type { SessionDetail } from "@/data/session-detail";
import {
  notifySummarySkipped,
  SummarySkippedError,
  summarizeSession,
  summaryRecoveryOptions,
  useSessionSummaryState,
} from "@/data/summarize";
import { transcribeSession, useTranscriptionState } from "@/data/transcribe";
import { captureOperationalError } from "@/lib/error-reporting";
import { requestAiDataSharingConsent } from "@/settings/ai-consent";
import { AiConsentRequiredError } from "@/settings/ai-consent-model";
import { createStyleHook } from "@/settings/theme-provider";
import { useProviderAccess } from "@/settings/use-provider-access";

import type { useNoteAudio } from "./use-note-audio";

export function NoteSummary({
  sessionId,
  active,
  localOnly = false,
  skipAutoSummary = false,
  visible,
  summary,
  hasTranscript,
  audio,
  onBeforeGenerate,
}: {
  sessionId: string;
  active: boolean;
  localOnly?: boolean;
  skipAutoSummary?: boolean;
  visible: boolean;
  summary: SessionDetail["summary"];
  hasTranscript: boolean;
  audio: ReturnType<typeof useNoteAudio>;
  onBeforeGenerate: () => Promise<void> | void;
}) {
  const styles = useStyles();
  const router = useRouter();
  const auth = useAuth();
  const locked = proLocked(auth);
  const canTranscribe = useProviderAccess("stt");
  const canSummarize = useProviderAccess("llm");
  const summaryState = useSessionSummaryState(sessionId);
  const transcription = useTranscriptionState(sessionId);
  useQuery(
    summaryRecoveryOptions(
      sessionId,
      visible &&
        !active &&
        hasTranscript &&
        canSummarize &&
        audio.data?.transcriptStatus === "complete" &&
        transcription !== "running",
    ),
  );
  const summaryPending = summaryState?.status === "pending";
  const summaryError =
    summaryState?.error instanceof AiConsentRequiredError
      ? null
      : summaryState?.error;
  const needsTranscription =
    Boolean(audio.data) && audio.data?.transcriptStatus !== "complete";
  const summarizeGuardRef = useRef(false);
  const summarizeConsent = useMutation({
    networkMode: "always",
    mutationFn: async () => {
      try {
        const decision = await requestAiDataSharingConsent({
          accountId: auth.session?.user.id ?? null,
          kinds: ["llm"],
          entryPoint: "summary",
          hasPro: auth.billing.isPro,
          bypass: auth.bypass,
        });
        if (decision !== "allowed") return false;
        void summarizeSession(sessionId, {
          beforeGenerate: onBeforeGenerate,
        }).catch((error) => notifySummarySkipped(sessionId, error));
        return true;
      } catch (error) {
        captureOperationalError(error, {
          operation: "summary_ai_consent",
        });
        throw error instanceof Error && error.message.trim()
          ? error
          : new Error("Couldn’t start summary. Please try again.");
      } finally {
        summarizeGuardRef.current = false;
      }
    },
  });
  const consentError =
    !active &&
    !needsTranscription &&
    !summaryPending &&
    summarizeConsent.error &&
    (summaryState?.submittedAt ?? 0) <= summarizeConsent.submittedAt
      ? summarizeConsent.error
      : null;
  const displayedSummaryError = consentError ?? summaryError;
  const summarySkipped = displayedSummaryError instanceof SummarySkippedError;

  const handleTranscribe = async () => {
    try {
      const decision = await requestAiDataSharingConsent({
        accountId: auth.session?.user.id ?? null,
        kinds: ["stt"],
        entryPoint: "transcription",
        hasPro: auth.billing.isPro,
        bypass: auth.bypass,
      });
      if (decision !== "allowed") return;
      void transcribeSession(sessionId);
    } catch (error) {
      captureOperationalError(error, {
        operation: "transcription_ai_consent",
      });
    }
  };

  const handleSummarize = () => {
    if (
      summarizeGuardRef.current ||
      summarizeConsent.isPending ||
      summaryPending
    )
      return;
    summarizeGuardRef.current = true;
    summarizeConsent.mutate();
  };

  if (!visible) return null;
  return (
    <ScrollView
      style={styles.summaryScroll}
      contentContainerStyle={styles.summary}
    >
      {summary && (
        <View>
          {summary.title !== "Summary" && (
            <Text style={styles.summaryTitle}>{summary.title}</Text>
          )}
          <MarkdownView markdown={summary.text} />
        </View>
      )}
      {!summary && (
        <Text style={styles.summaryText}>
          {active
            ? localOnly
              ? "Recording locally on this device. You can transcribe and summarize it later."
              : skipAutoSummary
                ? "Recording without automatic summaries. You can generate a summary later."
                : "Your summary will be generated after the meeting."
            : summaryPending
              ? "Generating summary…"
              : transcription === "running"
                ? "Finishing transcription. Your summary will follow automatically."
                : needsTranscription
                  ? "Your recording is saved. Finish transcription to get your summary."
                  : "Your meeting summary will appear here. Your memos are in the Memos tab."}
        </Text>
      )}
      {!active && needsTranscription && transcription !== "running" && (
        <>
          {!audio.availableLocally && <RemoteAudioCard {...audio.restore} />}
          {audio.availableLocally && locked && (
            <Text style={styles.lockedText}>
              Transcription requires Anarlog Pro.
            </Text>
          )}
          {audio.availableLocally && !locked && (
            <Button
              label={
                canTranscribe
                  ? "Retry transcription"
                  : "Choose transcription provider"
              }
              variant="ghost"
              size="small"
              onPress={() =>
                canTranscribe
                  ? void handleTranscribe()
                  : router.push("/settings/transcription-provider")
              }
            />
          )}
        </>
      )}
      {displayedSummaryError && (
        <Text accessibilityRole="alert" style={styles.summaryError}>
          {displayedSummaryError.message}
        </Text>
      )}
      {!active && !needsTranscription && locked && !summary && (
        <Text style={styles.lockedText}>Summaries require Anarlog Pro.</Text>
      )}
      {!active &&
        !needsTranscription &&
        !locked &&
        (!canSummarize ||
          displayedSummaryError ||
          summary ||
          hasTranscript) && (
          <Button
            label={
              !canSummarize
                ? "Choose summary provider"
                : displayedSummaryError && !summarySkipped
                  ? "Retry summary"
                  : summary
                    ? "Regenerate summary"
                    : "Generate summary"
            }
            loading={summaryPending || summarizeConsent.isPending}
            disabled={transcription === "running"}
            variant="ghost"
            size="small"
            onPress={() =>
              canSummarize
                ? handleSummarize()
                : router.push("/settings/summary-provider")
            }
          />
        )}
    </ScrollView>
  );
}

const useStyles = createStyleHook((Colors) => ({
  summary: {
    paddingHorizontal: Spacing.md,
    paddingBottom: Spacing.lg,
    gap: Spacing.md,
  },
  summaryTitle: { ...Typography.section, color: Colors.ink },
  summaryScroll: { flex: 1 },
  summaryText: { ...Typography.body, color: Colors.ink },
  lockedText: { ...Typography.caption, color: Colors.muted },
  summaryError: {
    ...Typography.caption,
    color: Colors.accent,
    marginTop: Spacing.sm,
  },
}));
