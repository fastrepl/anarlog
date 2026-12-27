import { Ionicons } from "@expo/vector-icons";
import { useRef, type ReactNode } from "react";
import { AccessibilityInfo, Text, View } from "react-native";
import Animated, { FadeIn } from "react-native-reanimated";

import { HEADING_MAX_SCALE, Spacing, Typography } from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
import { createStyleHook, useColors } from "@/settings/theme-provider";

const FADE_MS = 200;

export function CompletedStep({
  label,
  skipped = false,
}: {
  label: string;
  skipped?: boolean;
}) {
  const styles = useStyles();
  const Colors = useColors();
  return (
    <Animated.View
      accessible
      accessibilityLabel={label}
      entering={FadeIn.duration(FADE_MS)}
      style={styles.completed}
    >
      <Ionicons
        name={skipped ? "remove" : "checkmark"}
        size={16}
        color={skipped ? Colors.muted : Colors.success}
      />
      <Text style={styles.completedLabel}>{label}</Text>
    </Animated.View>
  );
}

export function ActiveStep({
  title,
  description,
  focusOnMount = false,
  children,
}: {
  title: string;
  description: string;
  focusOnMount?: boolean;
  children: ReactNode;
}) {
  const styles = useStyles();
  const heading = useRef<Text>(null);

  useMountEffect(() => {
    if (focusOnMount && heading.current)
      AccessibilityInfo.sendAccessibilityEvent(heading.current, "focus");
  });

  return (
    <Animated.View entering={FadeIn.duration(FADE_MS)} style={styles.active}>
      <View style={styles.copy}>
        <Text
          ref={heading}
          accessibilityRole="header"
          maxFontSizeMultiplier={HEADING_MAX_SCALE}
          style={styles.title}
        >
          {title}
        </Text>
        <Text style={styles.description}>{description}</Text>
      </View>
      <View style={styles.actions}>{children}</View>
    </Animated.View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  completed: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
    marginBottom: Spacing.compact,
  },
  completedLabel: {
    flexShrink: 1,
    ...Typography.stepLabel,
    color: Colors.muted,
  },
  active: {
    flexGrow: 1,
    justifyContent: "space-between",
    gap: Spacing.xl,
    paddingTop: Spacing.md,
  },
  copy: {
    gap: Spacing.compact,
  },
  title: {
    ...Typography.heading,
    color: Colors.ink,
  },
  description: {
    ...Typography.body,
    color: Colors.artDescription,
  },
  actions: {
    gap: Spacing.compact,
  },
}));
