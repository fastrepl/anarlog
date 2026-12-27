import type { ReactNode } from "react";
import {
  ActivityIndicator,
  Pressable,
  StyleSheet,
  Text,
  View,
  type StyleProp,
  type ViewStyle,
} from "react-native";

import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export function Button({
  label,
  accessibilityLabel,
  leading,
  trailing,
  loading = false,
  disabled = false,
  maxFontSizeMultiplier,
  onPress,
  size = "default",
  style,
  testID,
  variant = "primary",
}: {
  label: string;
  accessibilityLabel?: string;
  leading?: ReactNode;
  trailing?: ReactNode;
  loading?: boolean;
  disabled?: boolean;
  maxFontSizeMultiplier?: number;
  onPress: () => void;
  size?: "small" | "default" | "large";
  style?: StyleProp<ViewStyle>;
  testID?: string;
  variant?: "primary" | "secondary" | "outline" | "ghost" | "destructive";
}) {
  const styles = useStyles();
  const Colors = useColors();
  const foreground =
    variant === "primary"
      ? Colors.primaryForeground
      : variant === "destructive"
        ? Colors.destructiveForeground
        : Colors.ink;
  const variantStyle =
    variant === "primary"
      ? styles.primary
      : variant === "secondary"
        ? styles.secondary
        : variant === "outline"
          ? styles.outline
          : variant === "destructive"
            ? styles.destructive
            : styles.ghost;
  const sizeStyle =
    size === "small"
      ? styles.small
      : size === "large"
        ? styles.large
        : styles.default;

  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={accessibilityLabel}
      accessibilityState={{ busy: loading }}
      disabled={disabled || loading}
      onPress={onPress}
      testID={testID}
      style={({ pressed }) => [
        styles.base,
        variantStyle,
        sizeStyle,
        pressed &&
          (variant === "primary" || variant === "destructive"
            ? styles.pressedFilled
            : styles.pressed),
        (disabled || loading) && styles.disabled,
        style,
      ]}
    >
      <View style={[styles.content, trailing ? styles.fullWidth : null]}>
        {loading ? (
          <ActivityIndicator size="small" color={foreground} />
        ) : (
          leading
        )}
        <Text
          maxFontSizeMultiplier={maxFontSizeMultiplier}
          style={[
            styles.label,
            trailing ? styles.labelFill : styles.labelCentered,
            { color: foreground },
          ]}
        >
          {label}
        </Text>
        {trailing}
      </View>
    </Pressable>
  );
}

const useStyles = createStyleHook((Colors) => ({
  base: {
    alignItems: "center",
    justifyContent: "center",
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.xs,
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
  },
  content: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
  },
  fullWidth: {
    width: "100%",
  },
  primary: {
    backgroundColor: Colors.primary,
  },
  secondary: {
    backgroundColor: Colors.secondary,
  },
  outline: {
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.input,
    backgroundColor: Colors.background,
  },
  ghost: {
    backgroundColor: "transparent",
  },
  destructive: {
    backgroundColor: Colors.destructive,
  },
  small: {
    minHeight: ControlSize.compact,
    paddingHorizontal: Spacing.compact,
  },
  default: {
    minHeight: ControlSize.default,
  },
  large: {
    minHeight: ControlSize.large,
    paddingHorizontal: Spacing.lg,
  },
  pressed: {
    backgroundColor: Colors.accentSurface,
    transform: [{ translateY: 1 }],
  },
  pressedFilled: {
    opacity: 0.8,
    transform: [{ translateY: 1 }],
  },
  disabled: {
    opacity: 0.5,
  },
  label: {
    ...Typography.label,
  },
  labelCentered: {
    flexShrink: 1,
    textAlign: "center",
  },
  labelFill: {
    flex: 1,
  },
}));
