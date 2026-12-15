import { Platform, Pressable, Text, View } from "react-native";

import { ControlSize, Radius, Spacing, Typography } from "@/constants/theme";
import { createStyleHook } from "@/settings/theme-provider";

import { useGlass } from "./glass";
import { GlassTabs } from "./glass-controls";

export function PillTabs({
  labels,
  selectedIndex,
  onChange,
}: {
  labels: string[];
  selectedIndex: number;
  onChange: (index: number) => void;
}) {
  const styles = useStyles();
  const glass = useGlass();
  if (glass) {
    return (
      <GlassTabs
        labels={labels}
        selectedIndex={selectedIndex}
        onChange={onChange}
      />
    );
  }
  return (
    <View accessibilityRole="tablist" style={styles.track}>
      {labels.map((label, index) => {
        const selected = index === selectedIndex;
        return (
          <Pressable
            key={label}
            accessibilityRole="tab"
            accessibilityState={{ selected }}
            hitSlop={Spacing.xxs}
            onPress={() => {
              if (!selected || Platform.OS === "android") onChange(index);
            }}
            style={[styles.tab, selected && styles.selected]}
          >
            <Text numberOfLines={1} style={styles.label}>
              {label}
            </Text>
          </Pressable>
        );
      })}
    </View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  track: {
    flexDirection: "row",
    minHeight: ControlSize.default,
    padding: Spacing.xxs,
    gap: Spacing.xxs,
    borderRadius: Radius.pill,
    backgroundColor: Colors.segmentTrack,
  },
  tab: {
    flex: 1,
    alignItems: "center",
    justifyContent: "center",
    paddingHorizontal: Spacing.sm,
    paddingVertical: Spacing.xs,
    borderWidth: 1,
    borderColor: "transparent",
    borderRadius: Radius.pill,
  },
  selected: {
    borderColor: Colors.muted,
    backgroundColor: Colors.segmentSelected,
    shadowColor: Colors.shadow,
    shadowOffset: { width: 0, height: 1 },
    shadowOpacity: 1,
    shadowRadius: 2,
    elevation: 1,
  },
  label: {
    ...Typography.label,
    color: Colors.ink,
  },
}));
