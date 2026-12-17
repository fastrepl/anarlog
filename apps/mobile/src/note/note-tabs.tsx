import { useQuery } from "@tanstack/react-query";
import { unstable_getMaterialSymbolSourceAsync } from "expo-symbols";
import { useState, type ComponentType, type ReactNode } from "react";
import { Platform, View } from "react-native";
import {
  Tabs,
  type TabsHostProps,
  type TabsScreenProps,
} from "react-native-screens";
import { SafeAreaView } from "react-native-screens/experimental";

import { PillTabs } from "@/components/ui/pill-tabs";
import { Spacing } from "@/constants/theme";
import type { SessionViewSelection } from "@/data/session-view";
import { useAppColorScheme, useColors } from "@/settings/theme-provider";

const Host: ComponentType<TabsHostProps> = Tabs.Host;
const Screen: ComponentType<TabsScreenProps> = Tabs.Screen;

const items = {
  enhanced: { title: "Summary", symbol: "doc.text" },
  raw: { title: "Memos", symbol: "square.and.pencil" },
  transcript: { title: "Transcript", symbol: "waveform" },
} as const;

export function NoteTabs({
  tabs,
  selectedIndex,
  onChange,
  keyboardVisible,
  footer,
  children,
}: {
  tabs: SessionViewSelection["view"][];
  selectedIndex: number;
  onChange: (index: number) => void;
  keyboardVisible: boolean;
  footer: ReactNode;
  children: Record<keyof typeof items, ReactNode>;
}) {
  const scheme = useAppColorScheme();
  const colors = useColors();
  const [provenance, setProvenance] = useState(0);
  const { data: icons } = useQuery({
    queryKey: ["note-tab-icons"],
    enabled: Platform.OS === "android",
    networkMode: "always",
    staleTime: Infinity,
    queryFn: async () => ({
      enhanced: await unstable_getMaterialSymbolSourceAsync(
        "summarize",
        24,
        "white",
      ),
      raw: await unstable_getMaterialSymbolSourceAsync(
        "edit_note",
        24,
        "white",
      ),
      transcript: await unstable_getMaterialSymbolSourceAsync(
        "graphic_eq",
        24,
        "white",
      ),
    }),
  });
  const keys = tabs.map(({ type }) =>
    type === "enhanced" || type === "raw" ? type : "transcript",
  );
  const selected = keys[selectedIndex];
  const hidden = keys.length < 2 || keyboardVisible;

  if (Platform.OS === "web") {
    return (
      <>
        {children.enhanced}
        {children.transcript}
        <View
          style={{ flex: 1, display: selected === "raw" ? "flex" : "none" }}
        >
          {children.raw}
        </View>
        {footer}
        {!hidden && (
          <View style={{ margin: Spacing.md }}>
            <PillTabs
              labels={keys.map((key) => items[key].title)}
              selectedIndex={selectedIndex}
              onChange={onChange}
            />
          </View>
        )}
      </>
    );
  }

  return (
    <Host
      key={Platform.OS === "android" ? keys.join(";") : undefined}
      navStateRequest={{
        selectedScreenKey: selected,
        baseProvenance: provenance,
      }}
      colorScheme={scheme}
      tabBarHidden={hidden}
      ios={{ tabBarControllerMode: "tabBar", tabBarMinimizeBehavior: "never" }}
      onTabSelected={({ nativeEvent }) => {
        setProvenance(nativeEvent.provenance);
        if (nativeEvent.actionOrigin !== "user") return;
        const index = keys.findIndex(
          (key) => key === nativeEvent.selectedScreenKey,
        );
        if (
          index >= 0 &&
          (!nativeEvent.isRepeated || Platform.OS === "android")
        ) {
          onChange(index);
        }
      }}
    >
      {keys.map((key) => {
        const { title, symbol } = items[key];
        const icon = icons?.[key];
        const scrollUnderBar =
          Platform.OS === "ios" && key !== "raw" && !footer;
        return (
          <Screen
            key={key}
            screenKey={key}
            title={title}
            tabBarItemAccessibilityLabel={title}
            style={{ backgroundColor: colors.background }}
            ios={{
              icon: { type: "sfSymbol", name: symbol },
              overrideScrollViewContentInsetAdjustmentBehavior: key !== "raw",
            }}
            android={{
              icon: icon
                ? { type: "imageSource", imageSource: icon }
                : undefined,
            }}
            specialEffects={{
              repeatedTabSelection: { scrollToTop: false, popToRoot: false },
            }}
          >
            <SafeAreaView edges={{ bottom: !scrollUnderBar }}>
              {children[key]}
              {selected === key && footer}
            </SafeAreaView>
          </Screen>
        );
      })}
    </Host>
  );
}
