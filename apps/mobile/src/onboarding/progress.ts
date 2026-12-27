import AsyncStorage from "@react-native-async-storage/async-storage";

const onboardingStorageKey = "anarlog:onboarding:pending";

export type OnboardingProgress = "started" | "microphone_skipped" | null;

export async function readOnboardingProgress(): Promise<OnboardingProgress> {
  const stored = await AsyncStorage.getItem(onboardingStorageKey);
  if (stored === null || stored === "microphone_skipped") return stored;
  return "started";
}

async function saveOnboardingProgress(
  progress: OnboardingProgress,
): Promise<void> {
  if (progress) await AsyncStorage.setItem(onboardingStorageKey, progress);
  else await AsyncStorage.removeItem(onboardingStorageKey);
}

export const onboardingProgressWrite = {
  mutationFn: saveOnboardingProgress,
  scope: { id: "onboarding-progress" },
  retry: 2,
  retryDelay: 250,
};
