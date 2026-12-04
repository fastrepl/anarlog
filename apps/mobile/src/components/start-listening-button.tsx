import { Ionicons } from "@expo/vector-icons";
import { Pressable, Text, View } from "react-native";

import {
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  LISTENING_CONTROL_RADIUS,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export function StartListeningButton({
  onPress,
  locked = false,
}: {
  onPress: () => void;
  locked?: boolean;
}) {
  const styles = useStyles();
  const Colors = useColors();
  if (locked) {
    return (
      <View accessible style={[styles.button, styles.locked]}>
        <Ionicons name="lock-closed-outline" size={16} color={Colors.muted} />
        <Text style={[styles.label, styles.lockedLabel]}>
          Recording requires Anarlog Pro
        </Text>
      </View>
    );
  }
  return (
    <Pressable
      accessibilityRole="button"
      onPress={onPress}
      style={({ pressed }) => [styles.button, pressed && styles.buttonPressed]}
    >
      <View style={styles.dot} />
      <Text style={styles.label}>Start listening</Text>
    </Pressable>
  );
}

const useStyles = createStyleHook((Colors) => ({
  button: {
    height: LISTENING_CONTROL_HEIGHT,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    gap: Spacing.sm,
    marginHorizontal: Spacing.md,
    marginBottom: Spacing.xs,
    borderRadius: LISTENING_CONTROL_RADIUS,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.primary,
  },
  buttonPressed: {
    opacity: 0.6,
  },
  locked: {
    borderWidth: 1,
    borderColor: Colors.border,
    backgroundColor: Colors.surface,
  },
  lockedLabel: {
    color: Colors.muted,
  },
  dot: {
    width: 12,
    height: 12,
    borderRadius: 6,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.accent,
  },
  label: {
    ...Typography.section,
    color: Colors.primaryForeground,
  },
}));
