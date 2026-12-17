import { Ionicons } from "@expo/vector-icons";
import { Pressable, View } from "react-native";

import { PillTabs } from "@/components/ui/pill-tabs";
import { Spacing } from "@/constants/theme";
import { useColors } from "@/settings/theme-provider";

import { TranscriptPlayback, type PlaybackSource } from "./transcript-playback";

export type NoteTabBarProps = {
  tabs: { key: "enhanced" | "raw" | "transcript"; title: string }[];
  selectedIndex: number;
  onChange: (index: number) => void;
  playback: PlaybackSource | null;
};

export function NoteTabBar({
  tabs,
  selectedIndex,
  onChange,
  playback,
}: NoteTabBarProps) {
  const colors = useColors();
  return (
    <View
      style={{
        margin: Spacing.md,
        flexDirection: "row",
        alignItems: "center",
        gap: Spacing.sm,
      }}
    >
      <View style={{ flex: 1 }}>
        <PillTabs
          labels={tabs.map(({ title }) => title)}
          selectedIndex={selectedIndex}
          onChange={onChange}
        />
      </View>
      {playback && (
        <TranscriptPlayback
          key={`${playback.uri}:${playback.createdAt}`}
          source={playback}
        >
          {({ playing, label, toggle }) => (
            <Pressable
              accessibilityLabel={label}
              accessibilityRole="button"
              onPress={toggle}
              style={{
                padding: Spacing.md,
                borderRadius: 24,
                backgroundColor: colors.mutedSurface,
              }}
            >
              <Ionicons
                name={playing ? "pause" : "play"}
                size={20}
                color={colors.ink}
              />
            </Pressable>
          )}
        </TranscriptPlayback>
      )}
    </View>
  );
}
