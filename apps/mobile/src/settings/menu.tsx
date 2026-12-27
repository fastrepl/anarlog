import { Host, Icon, type IconName } from "@expo/ui";
import { Children, type ReactNode } from "react";
import {
  Platform,
  Pressable,
  Text,
  useWindowDimensions,
  View,
} from "react-native";

import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

const LEADING_SIZE = 28;
const STACKED_WIDTH_PER_SCALE = 125;

export function SettingsMenuGroup({
  title,
  children,
}: {
  title?: string;
  children: ReactNode;
}) {
  const styles = useStyles();
  return (
    <View style={styles.section}>
      {title && (
        <Text accessibilityRole="header" style={styles.label}>
          {title}
        </Text>
      )}
      <View style={styles.group}>
        {Children.toArray(children).map((child, index) => (
          <View key={index}>
            {index > 0 && <View style={styles.separator} />}
            {child}
          </View>
        ))}
      </View>
    </View>
  );
}

export function SettingsMenuLink({
  title,
  detail,
  leading,
  onPress,
}: {
  title: string;
  detail?: string;
  leading: ReactNode;
  onPress: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const { width, fontScale } = useWindowDimensions();
  const stacked = width / fontScale < STACKED_WIDTH_PER_SCALE;
  const copy = (
    <View style={[styles.copy, stacked ? styles.fullWidth : styles.fill]}>
      <Text style={styles.title}>{title}</Text>
      {detail && <Text style={styles.detail}>{detail}</Text>}
    </View>
  );
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={title}
      accessibilityValue={detail ? { text: detail } : undefined}
      onPress={onPress}
      style={({ pressed }) => [
        styles.row,
        stacked && styles.rowStacked,
        pressed && styles.pressed,
      ]}
    >
      {leading}
      {!stacked && copy}
      <Host style={styles.chevron} pointerEvents="none">
        <Icon
          name={Icon.select({
            ios: "chevron.right",
            android: import("@expo/material-symbols/chevron_right.xml"),
          })}
          size={12}
          color={Colors.muted}
        />
      </Host>
      {stacked && copy}
    </Pressable>
  );
}

export function SettingsMenuIcon({ name }: { name: IconName }) {
  const styles = useStyles();
  const Colors = useColors();
  return (
    <Host style={styles.icon} pointerEvents="none">
      <Icon name={name} size={20} color={Colors.muted} />
    </Host>
  );
}

const useStyles = createStyleHook((Colors) => ({
  section: { gap: Spacing.sm },
  label: {
    ...Typography.stepLabel,
    paddingHorizontal: Spacing.md,
    color: Colors.muted,
    textTransform: "uppercase",
  },
  group: {
    overflow: "hidden",
    borderRadius: Radius.group,
    borderCurve: CornerCurve.squircle,
    ...Platform.select({
      ios: { backgroundColor: Colors.mutedSurface },
      default: { borderWidth: 1, borderColor: Colors.border },
    }),
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    minHeight: ControlSize.row,
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.sm,
    gap: Spacing.sm,
  },
  rowStacked: {
    flexWrap: "wrap",
    justifyContent: "space-between",
    paddingHorizontal: Spacing.sm,
    rowGap: Spacing.xs,
  },
  pressed: { backgroundColor: Colors.accentSurface },
  icon: { width: LEADING_SIZE, height: LEADING_SIZE },
  chevron: { width: 12, height: 20 },
  copy: { gap: Spacing.xxs },
  fill: { flex: 1 },
  fullWidth: { width: "100%" },
  title: { ...Typography.label, color: Colors.ink },
  detail: { ...Typography.caption, color: Colors.muted },
  separator: { height: 1, backgroundColor: Colors.border },
}));
