import { useMutation, useQuery } from "@tanstack/react-query";
import * as LocalAuthentication from "expo-local-authentication";
import * as WebBrowser from "expo-web-browser";
import { Linking } from "react-native";

import { useAuth } from "@/auth/context";
import { requestAiDataSharingConsent } from "@/settings/ai-consent";
import {
  describeAiRecipient,
  PRIVACY_POLICY_URL,
  summarizeAiConsentStatus,
} from "@/settings/ai-consent-model";
import { authenticateForAppLock } from "@/settings/app-lock";
import {
  SettingsError,
  SettingsPage,
  SettingsRow,
} from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Switch, Text } from "@/settings/fields";
import {
  revokeAiDataSharingConsent,
  setPrivacyPreference,
  usePrivacyPreferences,
} from "@/settings/privacy-store";
import { readProviderConfig } from "@/settings/providers";
import { ON_DEVICE_TRANSCRIPTION_PROVIDER } from "@/settings/providers-model";

export default function PrivacySettings() {
  const auth = useAuth();
  const accountId = auth.session?.user.id ?? null;
  const preferences = usePrivacyPreferences();
  const security = useQuery({
    queryKey: ["device-security"],
    queryFn: () => LocalAuthentication.getEnrolledLevelAsync(),
  });
  const sttProvider = useQuery({
    queryKey: ["provider", accountId, "stt"],
    queryFn: () => readProviderConfig(accountId, "stt"),
  });
  const llmProvider = useQuery({
    queryKey: ["provider", accountId, "llm"],
    queryFn: () => readProviderConfig(accountId, "llm"),
  });
  const canUseAnarlog = auth.bypass || auth.billing.isPro;
  const activeRecipients = [
    ...(sttProvider.data &&
    sttProvider.data.provider !== ON_DEVICE_TRANSCRIPTION_PROVIDER &&
    (sttProvider.data.provider !== "anarlog" || canUseAnarlog)
      ? [describeAiRecipient("stt", sttProvider.data)]
      : []),
    ...(llmProvider.data &&
    (llmProvider.data.provider !== "anarlog" || canUseAnarlog)
      ? [describeAiRecipient("llm", llmProvider.data)]
      : []),
  ];
  const aiStatus = summarizeAiConsentStatus(
    preferences.aiConsentedRecipients,
    activeRecipients,
  );
  const save = useMutation({
    mutationFn: async ({
      key,
      value,
    }: {
      key: "analytics" | "errorReports" | "appLock";
      value: boolean;
    }) => {
      if (key === "appLock" && !(await authenticateForAppLock())) return;
      await setPrivacyPreference(key, value);
    },
  });
  const aiConsent = useMutation({
    mutationFn: async (allow: boolean) => {
      if (!allow) {
        await revokeAiDataSharingConsent();
        return;
      }
      await requestAiDataSharingConsent({
        accountId,
        kinds: ["stt", "llm"],
        entryPoint: "settings",
        hasPro: auth.billing.isPro,
        bypass: auth.bypass,
        includeInaccessible: activeRecipients.length === 0,
      });
    },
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
  const aiFooterText = !aiStatus.hasAnyConsent
    ? "Off. Audio recordings, transcripts, and meeting notes are not sent to third-party AI services until you allow them."
    : aiStatus.missingActiveRecipients.length > 0
      ? `Permission is still needed before sending data to ${aiStatus.missingActiveRecipients.map((recipient) => recipient.providerName).join(" and ")}. Turning this off revokes all third-party AI sharing.`
      : "Anarlog sends audio recordings for transcription and transcripts or meeting notes for summaries to your active AI providers. Turn this off anytime to revoke permission.";

  return (
    <SettingsPage title="Privacy">
      <FieldGroup.Section>
        <Switch
          label="Lock app"
          value={preferences.appLock}
          disabled={save.isPending || !security.data}
          onValueChange={(value) => save.mutate({ key: "appLock", value })}
        />
        <FieldGroup.SectionFooter>
          <Text>
            {security.data === LocalAuthentication.SecurityLevel.NONE
              ? "Set up a device passcode to lock Anarlog."
              : "Require Face ID, fingerprint, or your device passcode to open Anarlog. Recording continues while the app is locked."}
          </Text>
        </FieldGroup.SectionFooter>
      </FieldGroup.Section>
      <FieldGroup.Section title="Third-party AI sharing">
        <Switch
          label="Allow AI data sharing"
          value={aiStatus.hasAnyConsent}
          disabled={save.isPending || aiConsent.isPending}
          onValueChange={(value) => aiConsent.mutate(value)}
        />
        {aiStatus.hasAnyConsent &&
          aiStatus.missingActiveRecipients.length > 0 && (
            <SettingsRow
              title="Review new AI provider"
              value={aiStatus.missingActiveRecipients
                .map((recipient) => recipient.providerName)
                .join(", ")}
              onPress={() => {
                if (!aiConsent.isPending) aiConsent.mutate(true);
              }}
            />
          )}
        {activeRecipients.map((recipient) => {
          const allowed = aiStatus.consentedActiveRecipients.some(
            (item) => item.key === recipient.key,
          );
          return (
            <SettingsRow
              key={recipient.key}
              title={recipient.purposeSummary}
              description={recipient.providerName}
              value={allowed ? "Allowed" : "Not allowed"}
            />
          );
        })}
        <SettingsRow
          title="Privacy policy"
          onPress={() => {
            if (!openPrivacyPolicy.isPending) openPrivacyPolicy.mutate();
          }}
        />
        <FieldGroup.SectionFooter>
          <Text>{aiFooterText}</Text>
        </FieldGroup.SectionFooter>
        <SettingsError
          error={
            aiConsent.error ||
            openPrivacyPolicy.error ||
            sttProvider.error ||
            llmProvider.error
          }
        />
      </FieldGroup.Section>
      <FieldGroup.Section title="Help improve Anarlog">
        <Switch
          label="Usage analytics"
          value={preferences.analytics}
          disabled={save.isPending}
          onValueChange={(value) => save.mutate({ key: "analytics", value })}
        />
        <Switch
          label="Error reports"
          value={preferences.errorReports}
          disabled={save.isPending}
          onValueChange={(value) => save.mutate({ key: "errorReports", value })}
        />
        <FieldGroup.SectionFooter>
          <Text>
            Covers usage events and error reports. Notes, transcripts,
            recordings, and API keys are excluded.
          </Text>
        </FieldGroup.SectionFooter>
        <SettingsError error={save.error || security.error} />
      </FieldGroup.Section>
    </SettingsPage>
  );
}
