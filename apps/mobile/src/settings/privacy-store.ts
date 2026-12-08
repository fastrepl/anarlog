import AsyncStorage from "@react-native-async-storage/async-storage";
import { useSyncExternalStore } from "react";

import {
  AiConsentRequiredError,
  describeAiRecipient,
  hasAiRecipientConsent,
  normalizeConsentedRecipients,
  type AiConsentProviderRef,
  type AiConsentRecipient,
} from "./ai-consent-model";
import type { ProviderKind } from "./providers-model";

const STORAGE_KEY = "anarlog:device-privacy";
let snapshot = {
  ready: false,
  analytics: false,
  errorReports: false,
  appLock: false,
  aiConsentedRecipients: [] as string[],
};
const listeners = new Set<() => void>();
let loading: Promise<void> | undefined;

export function getPrivacyPreferences() {
  return snapshot;
}
export function subscribePrivacyPreferences(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
export function usePrivacyPreferences() {
  return useSyncExternalStore(
    subscribePrivacyPreferences,
    getPrivacyPreferences,
    getPrivacyPreferences,
  );
}
function publish(value: typeof snapshot) {
  snapshot = value;
  listeners.forEach((listener) => listener());
}
export function preferencesFromStoredValue(stored: string | null) {
  if (stored === null) {
    return {
      analytics: true,
      errorReports: true,
      appLock: false,
      aiConsentedRecipients: [] as string[],
    };
  }
  let value: unknown = null;
  try {
    value = JSON.parse(stored);
  } catch {}
  const preferences =
    value && typeof value === "object" && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {};
  // Every build has saved both sharing flags as booleans, so anything else
  // may hide an earlier opt-out: usage data stays off until the user chooses
  // again. Records saved before AI consent existed have no
  // aiConsentedRecipients, which means no consent.
  const sharingSaved =
    typeof preferences.analytics === "boolean" &&
    typeof preferences.errorReports === "boolean";
  return {
    analytics: sharingSaved && preferences.analytics === true,
    errorReports: sharingSaved && preferences.errorReports === true,
    appLock: preferences.appLock === true,
    aiConsentedRecipients: normalizeConsentedRecipients(
      preferences.aiConsentedRecipients,
    ),
  };
}

export function loadPrivacyPreferences(): Promise<void> {
  loading ??= (async () => {
    const stored = await AsyncStorage.getItem(STORAGE_KEY);
    publish({ ready: true, ...preferencesFromStoredValue(stored) });
  })().catch((error) => {
    // A failed read must not look like a first install: keep sharing off
    // until a later call reads the saved choices.
    loading = undefined;
    publish({
      ready: true,
      analytics: false,
      errorReports: false,
      appLock: false,
      aiConsentedRecipients: [],
    });
    throw error;
  });
  return loading;
}

// Tells Anarlog's API to skip its analytics. Send only to env.apiUrl.
export async function usageDataHeaders(): Promise<Record<string, string>> {
  await loadPrivacyPreferences().catch(() => {});
  return snapshot.analytics ? {} : { "x-anarlog-usage-data": "off" };
}

let saving = Promise.resolve();
function updatePrivacyPreferences(
  updater: (current: typeof snapshot) => typeof snapshot,
): Promise<void> {
  const operation = saving
    .catch(() => {})
    .then(async () => {
      await loadPrivacyPreferences();
      const updated = updater(snapshot);
      await AsyncStorage.setItem(STORAGE_KEY, JSON.stringify(updated));
      publish(updated);
    });
  saving = operation;
  return operation;
}

export function setPrivacyPreference(
  key: "analytics" | "errorReports" | "appLock",
  value: boolean,
): Promise<void> {
  return updatePrivacyPreferences((current) => ({ ...current, [key]: value }));
}

export function setUsageDataSharing(enabled: boolean): Promise<void> {
  return updatePrivacyPreferences((current) => ({
    ...current,
    analytics: enabled,
    errorReports: enabled,
  }));
}

export function grantAiDataSharingConsent(
  recipientKeys: readonly string[],
): Promise<void> {
  const additions = normalizeConsentedRecipients(recipientKeys);
  if (additions.length === 0) return Promise.resolve();
  return updatePrivacyPreferences((current) => ({
    ...current,
    aiConsentedRecipients: normalizeConsentedRecipients([
      ...current.aiConsentedRecipients,
      ...additions,
    ]),
  }));
}

export function revokeAiDataSharingConsent(
  recipientKeys?: readonly string[],
): Promise<void> {
  const removals = recipientKeys
    ? new Set(normalizeConsentedRecipients(recipientKeys))
    : null;
  return updatePrivacyPreferences((current) => ({
    ...current,
    aiConsentedRecipients: removals
      ? current.aiConsentedRecipients.filter((key) => !removals.has(key))
      : [],
  }));
}

export async function checkAiDataSharingConsent(
  kind: ProviderKind,
  config: AiConsentProviderRef,
): Promise<{ consented: boolean; recipient: AiConsentRecipient }> {
  await loadPrivacyPreferences().catch(() => {});
  const recipient = describeAiRecipient(kind, config);
  const consented = hasAiRecipientConsent(
    getPrivacyPreferences().aiConsentedRecipients,
    recipient.key,
  );
  return { consented, recipient };
}

export async function assertAiDataSharingConsent(
  kind: ProviderKind,
  config: AiConsentProviderRef,
): Promise<AiConsentRecipient> {
  const { consented, recipient } = await checkAiDataSharingConsent(
    kind,
    config,
  );
  if (!consented) {
    throw new AiConsentRequiredError(recipient);
  }
  return recipient;
}
