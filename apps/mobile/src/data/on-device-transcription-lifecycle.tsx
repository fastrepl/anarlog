import { AppState } from "react-native";

import { useMountEffect } from "@/lib/use-mount-effect";
import { shouldSyncAfterAppStateChange } from "@/sync/app-state";

import { retryPendingOnDeviceTranscriptions } from "./transcribe";

export function OnDeviceTranscriptionLifecycle() {
  useMountEffect(() => {
    let previousState = AppState.currentState;
    const subscription = AppState.addEventListener("change", (nextState) => {
      if (shouldSyncAfterAppStateChange(previousState, nextState))
        void retryPendingOnDeviceTranscriptions();
      previousState = nextState;
    });
    if (AppState.currentState === "active")
      void retryPendingOnDeviceTranscriptions();
    return () => subscription.remove();
  });
  return null;
}
