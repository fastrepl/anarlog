import { Pressable, Text, View } from "react-native";

import { ControlSize, Radius, Spacing, Typography } from "@/constants/theme";
import { createStyleHook } from "@/settings/theme-provider";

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
  return (
    <View accessibilityRole="tablist" style={styles.track}>
      {labels.map((label, index) => {
        const selected = index === selectedIndex;
        return (
          <Pressable
            key={label}
            accessibilityRole="tab"
            accessibilityState={{ selected }}
            onPress={() => {
              if (!selected) onChange(index);
            }}
            style={[styles.tab, selected && styles.selected]}
          >
            <Text
              numberOfLines={1}
              style={[styles.label, selected && styles.selectedLabel]}
            >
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
    height: ControlSize.compact,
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
    borderRadius: Radius.pill,
  },
  selected: {
    backgroundColor: Colors.segmentSelected,
    shadowColor: Colors.shadow,
    shadowOffset: { width: 0, height: 1 },
    shadowOpacity: 1,
    shadowRadius: 2,
    elevation: 1,
  },
  label: {
    ...Typography.label,
    color: Colors.muted,
  },
  selectedLabel: {
    color: Colors.ink,
  },
}));
