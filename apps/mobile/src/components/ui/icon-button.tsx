import { Pressable, StyleSheet, View } from "react-native";

import { ControlSize, CornerCurve, Radius, Spacing } from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

import { useGlass } from "./glass";
import { GlassIconButton, GlassIconButtonGroup } from "./glass-controls";
import { NativeIcon, type NativeIconName } from "./native-icon";

type IconButtonProps = {
  accessibilityLabel: string;
  disabled?: boolean;
  icon: NativeIconName;
  iconSize?: number;
  onPress: () => void;
  testID?: string;
  tone?: "default" | "muted" | "destructive";
};

function toneColor(
  Colors: ReturnType<typeof useColors>,
  tone: IconButtonProps["tone"],
) {
  return tone === "destructive"
    ? Colors.destructive
    : tone === "muted"
      ? Colors.muted
      : Colors.ink;
}

export function GlassIconButtons({ buttons }: { buttons: IconButtonProps[] }) {
  const styles = useStyles();
  const glass = useGlass();
  const Colors = useColors();

  if (glass) {
    return (
      <GlassIconButtonGroup
        buttons={buttons.map((button) => ({
          ...button,
          color: toneColor(Colors, button.tone),
          disabled: button.disabled ?? false,
          iconSize: button.iconSize ?? 20,
        }))}
      />
    );
  }

  return (
    <View style={styles.group}>
      {buttons.map((button) => (
        <IconButton key={button.accessibilityLabel} {...button} />
      ))}
    </View>
  );
}

export function IconButton({
  accessibilityLabel,
  disabled = false,
  icon,
  iconSize = 20,
  onPress,
  testID,
  tone = "default",
  variant = "ghost",
}: IconButtonProps & { variant?: "ghost" | "surface" | "glass" }) {
  const styles = useStyles();
  const Colors = useColors();
  const glass = useGlass();
  const color = toneColor(Colors, tone);

  if (variant === "glass" && glass) {
    return (
      <GlassIconButton
        accessibilityLabel={accessibilityLabel}
        color={color}
        disabled={disabled}
        icon={icon}
        iconSize={iconSize}
        onPress={onPress}
        testID={testID}
      />
    );
  }

  return (
    <Pressable
      accessibilityLabel={accessibilityLabel}
      accessibilityRole="button"
      disabled={disabled}
      onPress={onPress}
      testID={testID}
      style={({ pressed }) => [
        styles.button,
        variant === "surface" && styles.surface,
        pressed && styles.pressed,
        disabled && styles.disabled,
      ]}
    >
      <NativeIcon name={icon} size={iconSize} color={color} />
    </Pressable>
  );
}

const useStyles = createStyleHook((Colors) => ({
  group: {
    flexDirection: "row",
    gap: Spacing.xs,
  },
  button: {
    width: ControlSize.default,
    height: ControlSize.default,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
  },
  surface: {
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.border,
    backgroundColor: Colors.surface,
  },
  pressed: {
    backgroundColor: Colors.accentSurface,
  },
  disabled: {
    opacity: 0.45,
  },
}));
