import { useSyncExternalStore } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import Animated, { FadeInUp, FadeOutUp } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import { dismissToast, getToast, subscribeToast } from "@/lib/toast";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export function ToastHost() {
  const styles = useStyles();
  const Colors = useColors();
  const insets = useSafeAreaInsets();
  const toast = useSyncExternalStore(subscribeToast, getToast, getToast);
  if (!toast) return null;

  return (
    <Animated.View
      key={toast.id}
      entering={FadeInUp}
      exiting={FadeOutUp}
      pointerEvents="box-none"
      style={[styles.container, { top: insets.top + Spacing.sm }]}
    >
      <Pressable
        accessibilityHint="Dismisses the notification"
        accessibilityLiveRegion="polite"
        accessibilityRole="alert"
        onPress={() => dismissToast(toast.id)}
        style={styles.toast}
      >
        <View
          style={[
            styles.tone,
            {
              backgroundColor:
                toast.tone === "error"
                  ? Colors.alertForeground
                  : Colors.warning,
            },
          ]}
        />
        <View style={styles.text}>
          <Text style={styles.title}>{toast.title}</Text>
          {toast.description && (
            <Text style={styles.description}>{toast.description}</Text>
          )}
        </View>
      </Pressable>
    </Animated.View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  container: {
    position: "absolute",
    left: Spacing.md,
    right: Spacing.md,
    zIndex: 1000,
  },
  toast: {
    flexDirection: "row",
    gap: Spacing.compact,
    paddingVertical: Spacing.compact,
    paddingHorizontal: Spacing.md,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.border,
    borderRadius: Radius.card,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.popover,
    shadowColor: Colors.shadow,
    shadowOffset: { width: 0, height: 4 },
    shadowOpacity: 1,
    shadowRadius: 12,
    elevation: 4,
  },
  tone: {
    width: 3,
    borderRadius: Radius.pill,
  },
  text: {
    flex: 1,
    gap: Spacing.xs,
  },
  title: {
    ...Typography.label,
    color: Colors.ink,
  },
  description: {
    ...Typography.caption,
    color: Colors.muted,
  },
}));
