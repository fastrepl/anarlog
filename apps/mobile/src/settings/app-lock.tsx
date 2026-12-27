import { Ionicons } from "@expo/vector-icons";
import { useMutation } from "@tanstack/react-query";
import * as LocalAuthentication from "expo-local-authentication";
import { useSyncExternalStore } from "react";
import { AppState, Modal, ScrollView, Text, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { Button } from "@/components/ui/button";
import {
  HEADING_MAX_SCALE,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
import { createStyleHook, useColors } from "@/settings/theme-provider";

import { AppLockController } from "./app-lock-model";
import { loadPrivacyPreferences, usePrivacyPreferences } from "./privacy-store";

const controller = new AppLockController();

export async function authenticateForAppLock(): Promise<boolean> {
  if (!controller.beginAuthentication()) return false;
  let success = false;
  try {
    const result = await LocalAuthentication.authenticateAsync({
      promptMessage: "Unlock Anarlog",
      cancelLabel: "Cancel",
      fallbackLabel: "Use passcode",
      biometricsSecurityLevel: "strong",
    });
    success = result.success;
    return success;
  } finally {
    controller.finishAuthentication(success);
  }
}

export function AppLock() {
  const styles = useStyles();
  const Colors = useColors();
  const preferences = usePrivacyPreferences();
  const { locked, covered } = useSyncExternalStore(
    controller.subscribe,
    controller.getSnapshot,
    controller.getSnapshot,
  );
  const load = useMutation({ mutationFn: loadPrivacyPreferences });
  const unlock = useMutation({ mutationFn: authenticateForAppLock });
  useMountEffect(() => {
    load.mutate();
    controller.appStateChanged(AppState.currentState);
    const subscription = AppState.addEventListener("change", (state) =>
      controller.appStateChanged(state),
    );
    return () => subscription.remove();
  });
  if (preferences.ready && (!preferences.appLock || (!locked && !covered)))
    return null;
  return (
    <Modal visible animationType="none" onRequestClose={() => {}}>
      <View style={styles.cover}>
        <SafeAreaView style={styles.safeArea}>
          <ScrollView
            alwaysBounceVertical={false}
            contentContainerStyle={styles.content}
          >
            {preferences.ready && (
              <View
                accessibilityElementsHidden
                importantForAccessibility="no-hide-descendants"
                style={styles.badge}
              >
                <Ionicons
                  name="lock-closed-outline"
                  size={24}
                  color={Colors.ink}
                />
              </View>
            )}
            <Text
              accessibilityRole="header"
              maxFontSizeMultiplier={HEADING_MAX_SCALE}
              style={styles.title}
            >
              Anarlog
            </Text>
            {preferences.ready ? (
              <Button
                label="Unlock"
                loading={unlock.isPending}
                onPress={() => unlock.mutate()}
                style={styles.action}
              />
            ) : load.error ? (
              <Button
                label="Try again"
                onPress={() => load.mutate()}
                style={styles.action}
              />
            ) : (
              <Text style={styles.copy}>Opening your notes…</Text>
            )}
            {unlock.error && (
              <Text accessibilityRole="alert" style={styles.error}>
                Could not unlock. Please try again.
              </Text>
            )}
          </ScrollView>
        </SafeAreaView>
      </View>
    </Modal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  cover: { flex: 1, backgroundColor: Colors.background },
  safeArea: { flex: 1 },
  content: {
    flexGrow: 1,
    justifyContent: "center",
    alignItems: "center",
    paddingHorizontal: Spacing.lg,
    paddingVertical: Spacing.md,
  },
  badge: {
    width: 56,
    height: 56,
    alignItems: "center",
    justifyContent: "center",
    marginBottom: Spacing.md,
    borderRadius: Radius.pill,
    backgroundColor: Colors.mutedSurface,
  },
  title: { ...Typography.heading, textAlign: "center", color: Colors.ink },
  action: { marginTop: Spacing.lg },
  copy: {
    ...Typography.body,
    marginTop: Spacing.sm,
    textAlign: "center",
    color: Colors.muted,
  },
  error: {
    ...Typography.body,
    marginTop: Spacing.md,
    textAlign: "center",
    color: Colors.alertForeground,
  },
}));
