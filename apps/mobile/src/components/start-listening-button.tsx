import { Ionicons } from "@expo/vector-icons";
import { Pressable, Text } from "react-native";

import { DockColors } from "@/constants/dock-colors";
import {
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  LISTENING_CONTROL_RADIUS,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useAppColorScheme } from "@/settings/theme-provider";

export function StartListeningButton({ onPress }: { onPress: () => void }) {
  const styles = useStyles();
  const record = DockColors[useAppColorScheme()].record;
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
      <Ionicons name="mic-outline" size={18} color={record.ink} />
      <Text style={[styles.label, { color: record.ink }]}>Start listening</Text>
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
  },
}));
