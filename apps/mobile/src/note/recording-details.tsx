import { useRouter } from "expo-router";
import { Pressable, Text, View } from "react-native";

import { useAuth } from "@/auth/context";
import { AudioChip } from "@/components/audio-chip";
import { RecordingSyncCard } from "@/components/recording-sync-card";
import { RemoteAudioCard } from "@/components/remote-audio-card";
import { Spacing, Typography } from "@/constants/theme";
import {
  getTranscriptionSetupFailure,
  transcribeSession,
  useTranscriptionSetupFailure,
  useTranscriptionState,
  type TranscriptionSetupFailure,
} from "@/data/transcribe";
import { captureOperationalError } from "@/lib/error-reporting";
import { requestAiDataSharingConsent } from "@/settings/ai-consent";
import { languageName } from "@/settings/languages";
import { usePreferences } from "@/settings/preferences";
import { createStyleHook } from "@/settings/theme-provider";
import { useProviderAccess } from "@/settings/use-provider-access";

import { DESKTOP_TRANSCRIPTION_NOTE } from "./note-summary";
import type { useNoteAudio } from "./use-note-audio";

function setupFailureAction(
  failure: TranscriptionSetupFailure,
  language: string,
  hasPro: boolean,
) {
  switch (failure) {
    case "on_device_assets_missing":
      return `Apple's ${language} speech model isn't on this iPhone yet — tap to download it`;
    case "on_device_language_unsupported":
      return `On-device transcription doesn't support ${language} — tap to ${hasPro ? "use Anarlog Pro" : "set up your own provider"}`;
    case "on_device_unavailable":
      return "On-device transcription isn't available on this iPhone — tap to choose a provider";
  }
}

export function RecordingDetails({
  sessionId,
  audio,
  hasTranscript,
}: {
  sessionId: string;
  audio: ReturnType<typeof useNoteAudio>;
  hasTranscript: boolean | undefined;
}) {
  const styles = useStyles();
  const router = useRouter();
  const auth = useAuth();
  const canTranscribe = useProviderAccess("stt");
  const transcription = useTranscriptionState(sessionId);
  const setupFailure = useTranscriptionSetupFailure(sessionId);
  const language = languageName(usePreferences().ai_language);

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
    } catch (error) {
      captureOperationalError(error, {
        operation: "transcription_ai_consent",
      });
      return;
    }
    await transcribeSession(sessionId);
    if (getTranscriptionSetupFailure(sessionId))
      router.push("/settings/transcription-provider");
  };
  return (
    <>
      {audio.data && audio.availableLocally && audio.file && (
        <View key={`${audio.file.uri}:${audio.data.createdAt}`}>
          <AudioChip
            sessionId={sessionId}
            relativePath={audio.data.localRelativePath ?? audio.data.filename}
            uri={audio.file.uri}
            filename={audio.data.filename}
            sizeBytes={audio.data.sizeBytes}
          />
          <RecordingSyncCard audio={audio.data} />
        </View>
      )}
      {audio.data && !audio.availableLocally && (
        <RemoteAudioCard {...audio.restore} />
      )}
      {audio.data &&
        audio.data.transcriptStatus !== "complete" &&
        audio.data.recordedWithoutTranscription && (
          <Text style={styles.transcribeStatus}>
            {DESKTOP_TRANSCRIPTION_NOTE}
          </Text>
        )}
      {audio.data &&
        audio.availableLocally &&
        audio.data.transcriptStatus !== "complete" &&
        !audio.data.recordedWithoutTranscription &&
        (hasTranscript === false ||
          audio.data.transcriptStatus === "processing") &&
        (transcription === "running" ? (
          <Text style={styles.transcribeStatus}>Transcribing…</Text>
        ) : (
          <Pressable
            hitSlop={4}
            onPress={() =>
              canTranscribe
                ? void handleTranscribe()
                : router.push("/settings/transcription-provider")
            }
            style={({ pressed }) => pressed && styles.transcribePressed}
          >
            <Text style={styles.transcribeAction}>
              {!canTranscribe
                ? "Choose transcription provider"
                : setupFailure
                  ? setupFailureAction(
                      setupFailure,
                      language,
                      auth.billing.isPro || auth.bypass,
                    )
                  : transcription === "failed"
                    ? "Transcription failed — tap to retry"
                    : "Tap to transcribe"}
            </Text>
          </Pressable>
        ))}
    </>
  );
}

const useStyles = createStyleHook((Colors) => ({
  transcribeStatus: {
    marginHorizontal: Spacing.md,
    marginTop: Spacing.xs,
    ...Typography.caption,
    color: Colors.muted,
  },
  transcribeAction: {
    marginHorizontal: Spacing.md,
    marginTop: Spacing.xs,
    ...Typography.captionStrong,
    color: Colors.ink,
  },
  transcribePressed: { opacity: 0.6 },
}));
