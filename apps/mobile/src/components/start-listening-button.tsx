import { Pressable, Text, View } from "react-native";

import { useGlass } from "@/components/ui/glass";
import { GlassStartListeningButton } from "@/components/ui/glass-controls";
import {
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  LISTENING_CONTROL_RADIUS,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook } from "@/settings/theme-provider";

export function StartListeningButton({ onPress }: { onPress: () => void }) {
  const styles = useStyles();
  const glass = useGlass();
  if (glass) return <GlassStartListeningButton onPress={onPress} />;
  return (
    <Pressable
      accessibilityRole="button"
      onPress={onPress}
      testID="start-listening"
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
    opacity: 0.9,
  },
  dot: {
    width: 10,
    height: 10,
    borderRadius: Radius.pill,
    backgroundColor: Colors.accent,
  },
  label: {
    ...Typography.bodyStrong,
    color: Colors.primaryForeground,
  },
}));
