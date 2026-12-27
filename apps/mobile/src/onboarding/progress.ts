import AsyncStorage from "@react-native-async-storage/async-storage";

const onboardingStorageKey = "anarlog:onboarding:pending";

export async function isOnboardingPending(): Promise<boolean> {
  return (await AsyncStorage.getItem(onboardingStorageKey)) !== null;
}

export async function beginOnboarding(): Promise<void> {
  await AsyncStorage.setItem(onboardingStorageKey, "true");
}

export async function completeOnboarding(): Promise<void> {
  await AsyncStorage.removeItem(onboardingStorageKey);
}
