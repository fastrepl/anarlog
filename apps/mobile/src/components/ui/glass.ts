import {
  isGlassEffectAPIAvailable,
  isLiquidGlassAvailable,
} from "expo-glass-effect";
import { useSyncExternalStore } from "react";
import { AccessibilityInfo } from "react-native";

const glassAvailable = isLiquidGlassAvailable() && isGlassEffectAPIAvailable();

let reduceTransparency: boolean | undefined;
const listeners = new Set<() => void>();

function setReduceTransparency(enabled: boolean) {
  if (enabled === reduceTransparency) return;
  reduceTransparency = enabled;
  for (const listener of listeners) listener();
}

if (glassAvailable) {
  void AccessibilityInfo.isReduceTransparencyEnabled().then((enabled) => {
    if (reduceTransparency === undefined) setReduceTransparency(enabled);
  });
  AccessibilityInfo.addEventListener(
    "reduceTransparencyChanged",
    setReduceTransparency,
  );
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

const getSnapshot = () => glassAvailable && reduceTransparency === false;

export function useGlass(): boolean {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
