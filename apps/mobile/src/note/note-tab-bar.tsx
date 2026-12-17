import { View } from "react-native";

import { PillTabs } from "@/components/ui/pill-tabs";
import { Spacing } from "@/constants/theme";

export type NoteTabBarProps = {
  tabs: { key: "enhanced" | "raw" | "transcript"; title: string }[];
  selectedIndex: number;
  onChange: (index: number) => void;
};

export function NoteTabBar({ tabs, selectedIndex, onChange }: NoteTabBarProps) {
  return (
    <View style={{ margin: Spacing.md }}>
      <PillTabs
        labels={tabs.map(({ title }) => title)}
        selectedIndex={selectedIndex}
        onChange={onChange}
      />
    </View>
  );
}
