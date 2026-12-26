import { GlassView } from "expo-glass-effect";
import type { ReactNode } from "react";
import {
  StyleSheet,
  View,
  type StyleProp,
  type ViewProps,
  type ViewStyle,
} from "react-native";

import { CornerCurve } from "@/constants/theme";
import { createStyleHook, useAppColorScheme } from "@/settings/theme-provider";

import { useGlass } from "./glass";

export function GlassSurface({
  children,
  radius,
  style,
  ...props
}: {
  children: ReactNode;
  radius: number;
  style?: StyleProp<ViewStyle>;
} & Omit<ViewProps, "style">) {
  const styles = useStyles();
  const glass = useGlass();
  const colorScheme = useAppColorScheme();
  const shape = { borderRadius: radius, borderCurve: CornerCurve.squircle };

  return (
    <View {...props} style={[shape, !glass && styles.fallback, style]}>
      {glass && (
        <GlassView
          colorScheme={colorScheme}
          glassEffectStyle="regular"
          pointerEvents="none"
          style={[StyleSheet.absoluteFill, shape]}
        />
      )}
      {children}
    </View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  fallback: {
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.border,
    backgroundColor: Colors.surface,
    shadowColor: Colors.ink,
    shadowOffset: { width: 0, height: 2 },
    shadowOpacity: 0.1,
    shadowRadius: 8,
    elevation: 4,
  },
}));
