import { Ionicons } from "@expo/vector-icons";
import { Pressable, Text } from "react-native";

import {
  Colors,
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  LISTENING_CONTROL_RADIUS,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useAppColorScheme } from "@/settings/theme-provider";

const RECORD_COLORS = {
  light: {
    fill: "linear-gradient(to bottom, #FFF3C6, #FCDA86)",
    pressedFill: "linear-gradient(to bottom, #F9D783, #FCE39F)",
    base: "#FCDA86",
    border: "rgba(180, 83, 9, 0.35)",
    shadow:
      "inset 0px 1px 0px rgba(255, 255, 255, 0.7), inset 0px -1px 0px rgba(180, 83, 9, 0.2), 0px 1px 1px rgba(180, 83, 9, 0.25), 0px 6px 20px rgba(0, 0, 0, 0.1)",
    pressedShadow:
      "inset 0px 1px 0px rgba(180, 83, 9, 0.25), 0px 1px 2px rgba(0, 0, 0, 0.08)",
  },
  dark: {
    fill: "linear-gradient(to bottom, #DDB365, #C4934A)",
    pressedFill: "linear-gradient(to bottom, #BC8B42, #D0A358)",
    base: "#C4934A",
    border: "rgba(92, 64, 18, 0.6)",
    shadow:
      "inset 0px 1px 0px rgba(255, 255, 255, 0.35), inset 0px -1px 0px rgba(92, 64, 18, 0.2), 0px 1px 1px rgba(92, 64, 18, 0.5), 0px 6px 20px rgba(0, 0, 0, 0.32)",
    pressedShadow:
      "inset 0px 1px 0px rgba(92, 64, 18, 0.25), 0px 1px 2px rgba(0, 0, 0, 0.3)",
  },
} as const;

export function StartListeningButton({ onPress }: { onPress: () => void }) {
  const styles = useStyles();
  const record = RECORD_COLORS[useAppColorScheme()];
  return (
    <Pressable
      accessibilityRole="button"
      onPress={onPress}
      testID="start-listening"
      style={({ pressed }) => [
        styles.button,
        {
          backgroundColor: record.base,
          borderColor: record.border,
          boxShadow: pressed ? record.pressedShadow : record.shadow,
          experimental_backgroundImage: pressed
            ? record.pressedFill
            : record.fill,
        },
      ]}
    >
      <Ionicons name="mic-outline" size={18} color={Colors.ink} />
      <Text style={styles.label}>Start listening</Text>
    </Pressable>
  );
}

const useStyles = createStyleHook(() => ({
  button: {
    minHeight: LISTENING_CONTROL_HEIGHT,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    gap: Spacing.sm,
    marginHorizontal: Spacing.md,
    marginBottom: Spacing.xs,
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.xs,
    borderWidth: 1,
    borderRadius: LISTENING_CONTROL_RADIUS,
    borderCurve: CornerCurve.squircle,
  },
  label: {
    ...Typography.bodyStrong,
    flexShrink: 1,
    textAlign: "center",
    color: Colors.ink,
  },
}));
