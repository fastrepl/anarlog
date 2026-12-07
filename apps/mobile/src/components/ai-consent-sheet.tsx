import { Ionicons } from "@expo/vector-icons";
import { useMutation } from "@tanstack/react-query";
import * as WebBrowser from "expo-web-browser";
import { useSyncExternalStore } from "react";
import {
  Linking,
  Modal,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  View,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import {
  getAiConsentPrompt,
  resolveAiConsentPrompt,
  subscribeAiConsentPrompt,
  type AiConsentDecision,
  type AiConsentPromptRequest,
} from "@/settings/ai-consent";
import { PRIVACY_POLICY_URL } from "@/settings/ai-consent-model";
import { createStyleHook, useColors } from "@/settings/theme-provider";

function sheetTitle(prompt: AiConsentPromptRequest): string {
  const hasStt = prompt.recipients.some(
    (recipient) => recipient.kind === "stt",
  );
  const hasLlm = prompt.recipients.some(
    (recipient) => recipient.kind === "llm",
  );
  if (hasStt && hasLlm) return "Share meeting data with AI?";
  if (hasStt) return "Share audio for transcription?";
  return "Share notes for AI summaries?";
}

function AiConsentSheet({ prompt }: { prompt: AiConsentPromptRequest }) {
  const styles = useStyles();
  const Colors = useColors();
  const insets = useSafeAreaInsets();

  const respond = useMutation({
    mutationFn: (decision: AiConsentDecision) =>
      resolveAiConsentPrompt(decision),
  });
  const openPrivacyPolicy = useMutation({
    mutationFn: async () => {
      try {
        await WebBrowser.openBrowserAsync(PRIVACY_POLICY_URL);
      } catch {
        await Linking.openURL(PRIVACY_POLICY_URL);
      }
    },
  });

  const busy = respond.isPending;
  const hasStt = prompt.recipients.some(
    (recipient) => recipient.kind === "stt",
  );
  const isRecording = prompt.entryPoint === "recording";
  const secondaryDecision: AiConsentDecision = isRecording
    ? hasStt
      ? "local_only"
      : "without_summaries"
    : "declined";
  const secondaryLabel = isRecording
    ? hasStt
      ? "Record Locally Only"
      : "Record Without Summaries"
    : "Not Now";
  const hasManagedRecipient = prompt.recipients.some(
    (recipient) => recipient.isAnarlogManaged,
  );
  const hasExternalRecipient = prompt.recipients.some(
    (recipient) => !recipient.isAnarlogManaged,
  );
  const protectionNote =
    hasManagedRecipient && hasExternalRecipient
      ? "Anarlog Cloud does not use your recordings, transcripts, or notes to train AI models and requires equivalent data protection from its AI providers. Data sent directly to your own configured provider is governed by your agreement with that provider. You can change or revoke permission anytime in Settings → Privacy."
      : hasManagedRecipient
        ? "Anarlog Cloud does not use your recordings, transcripts, or notes to train AI models and requires equivalent data protection from its AI providers. You can change or revoke permission anytime in Settings → Privacy."
        : "Your data is sent directly to the third-party provider you configured under their terms and privacy policy. You can change or revoke permission anytime in Settings → Privacy.";

  const handleDismiss = () => {
    if (!busy) respond.mutate("declined");
  };

  return (
    <Modal
      animationType="slide"
      onRequestClose={handleDismiss}
      presentationStyle="overFullScreen"
      statusBarTranslucent
      transparent
      visible
    >
      <View accessibilityViewIsModal style={styles.container}>
        <Pressable
          accessibilityLabel="Dismiss AI data sharing prompt"
          accessibilityRole="button"
          disabled={busy}
          onPress={handleDismiss}
          style={styles.scrim}
        />
        <View
          style={[
            styles.sheet,
            { paddingBottom: Math.max(insets.bottom, Spacing.md) },
          ]}
        >
          <View style={styles.handleRow}>
            <View style={styles.handle} />
          </View>
          <View style={styles.header}>
            <View style={styles.badge}>
              <Ionicons
                name="shield-checkmark-outline"
                size={20}
                color={Colors.ink}
              />
            </View>
            <Text accessibilityRole="header" style={styles.title}>
              {sheetTitle(prompt)}
            </Text>
            <Text style={styles.subtitle}>
              {isRecording && hasStt
                ? "Before Anarlog sends any content off your device, review what is shared and who receives it. You can also record locally without AI."
                : "Before Anarlog sends any content off your device, review what is shared and who receives it."}
            </Text>
          </View>

          <ScrollView
            bounces={false}
            contentContainerStyle={styles.scrollContent}
            style={styles.scroll}
          >
            {prompt.recipients.map((recipient) => (
              <Card key={recipient.key} style={styles.recipientCard}>
                <View style={styles.recipientHeader}>
                  <Ionicons
                    name={
                      recipient.kind === "stt"
                        ? "mic-outline"
                        : "sparkles-outline"
                    }
                    size={18}
                    color={Colors.ink}
                  />
                  <Text style={styles.recipientPurpose}>
                    {recipient.purposeSummary}
                  </Text>
                </View>
                <View style={styles.detailBlock}>
                  <Text style={styles.detailLabel}>What is sent</Text>
                  <Text style={styles.detailText}>{recipient.dataSummary}</Text>
                </View>
                <View style={styles.detailBlock}>
                  <Text style={styles.detailLabel}>Who receives it</Text>
                  <Text style={styles.detailText}>
                    {recipient.recipientSummary}
                  </Text>
                </View>
              </Card>
            ))}

            <Text style={styles.note}>{protectionNote}</Text>

            <Pressable
              accessibilityRole="link"
              disabled={openPrivacyPolicy.isPending}
              onPress={() => openPrivacyPolicy.mutate()}
              style={({ pressed }) => [
                styles.policyLink,
                pressed && styles.policyLinkPressed,
              ]}
            >
              <Text style={styles.policyLinkText}>Read Privacy Policy</Text>
              <Ionicons name="open-outline" size={14} color={Colors.ink} />
            </Pressable>
          </ScrollView>

          {(respond.error || openPrivacyPolicy.error) && (
            <Text accessibilityRole="alert" style={styles.error}>
              Could not save your choice. Please try again.
            </Text>
          )}

          <View style={styles.actions}>
            <Button
              label="Allow & Continue"
              loading={respond.isPending && respond.variables === "allowed"}
              disabled={busy}
              onPress={() => respond.mutate("allowed")}
              size="large"
              variant="primary"
            />
            <Button
              label={secondaryLabel}
              disabled={busy}
              onPress={() => respond.mutate(secondaryDecision)}
              size="large"
              variant="secondary"
            />
          </View>
        </View>
      </View>
    </Modal>
  );
}

export function AiConsentHost() {
  const prompt = useSyncExternalStore(
    subscribeAiConsentPrompt,
    getAiConsentPrompt,
    getAiConsentPrompt,
  );
  if (!prompt) return null;
  return <AiConsentSheet key={prompt.id} prompt={prompt} />;
}

const useStyles = createStyleHook((Colors) => ({
  container: {
    flex: 1,
    justifyContent: "flex-end",
  },
  scrim: {
    position: "absolute",
    top: 0,
    right: 0,
    bottom: 0,
    left: 0,
    backgroundColor: Colors.scrim,
  },
  sheet: {
    maxHeight: "88%",
    borderWidth: StyleSheet.hairlineWidth,
    borderBottomWidth: 0,
    borderColor: Colors.border,
    borderTopLeftRadius: Radius.sheet,
    borderTopRightRadius: Radius.sheet,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.background,
    paddingHorizontal: Spacing.lg,
    shadowColor: Colors.ink,
    shadowOffset: { width: 0, height: -4 },
    shadowOpacity: 0.14,
    shadowRadius: 16,
    elevation: 10,
  },
  handleRow: {
    height: 24,
    alignItems: "center",
    justifyContent: "center",
  },
  handle: {
    width: 36,
    height: 4,
    borderRadius: 2,
    backgroundColor: Colors.border,
  },
  header: {
    gap: Spacing.xs,
    paddingBottom: Spacing.md,
  },
  badge: {
    width: 36,
    height: 36,
    borderRadius: Radius.card,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.mutedSurface,
    alignItems: "center",
    justifyContent: "center",
    marginBottom: Spacing.xs,
  },
  title: {
    ...Typography.section,
    color: Colors.ink,
  },
  subtitle: {
    ...Typography.body,
    color: Colors.muted,
  },
  scroll: {
    flexShrink: 1,
  },
  scrollContent: {
    gap: Spacing.sm,
    paddingBottom: Spacing.md,
  },
  recipientCard: {
    padding: Spacing.md,
    gap: Spacing.sm,
  },
  recipientHeader: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
  },
  recipientPurpose: {
    ...Typography.bodyStrong,
    color: Colors.ink,
    flex: 1,
  },
  detailBlock: {
    gap: 2,
  },
  detailLabel: {
    ...Typography.captionStrong,
    color: Colors.muted,
  },
  detailText: {
    ...Typography.caption,
    color: Colors.ink,
  },
  note: {
    ...Typography.caption,
    color: Colors.muted,
    marginTop: Spacing.xs,
  },
  policyLink: {
    alignSelf: "flex-start",
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.xs,
    paddingVertical: Spacing.xs,
  },
  policyLinkPressed: {
    opacity: 0.6,
  },
  policyLinkText: {
    ...Typography.captionStrong,
    color: Colors.ink,
    textDecorationLine: "underline",
  },
  error: {
    ...Typography.caption,
    color: Colors.destructive,
    marginBottom: Spacing.sm,
  },
  actions: {
    gap: Spacing.sm,
    paddingTop: Spacing.sm,
  },
}));
