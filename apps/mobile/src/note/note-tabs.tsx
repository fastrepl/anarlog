import { useState, type ComponentType, type ReactNode } from "react";
import { Platform, View } from "react-native";
import {
  Tabs,
  type TabsHostProps,
  type TabsScreenProps,
} from "react-native-screens";
import { SafeAreaView } from "react-native-screens/experimental";

import type { SessionViewSelection } from "@/data/session-view";
import { useAppColorScheme, useColors } from "@/settings/theme-provider";

import { NoteTabBar } from "./note-tab-bar";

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
  const keys = tabs.map(({ type }) =>
    type === "enhanced" || type === "raw" ? type : "transcript",
  );
  const selected = keys[selectedIndex];
  const hidden = keys.length < 2 || keyboardVisible;

  if (Platform.OS !== "ios") {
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
          <NoteTabBar
            tabs={keys.map((key) => ({ key, title: items[key].title }))}
            selectedIndex={selectedIndex}
            onChange={onChange}
          />
        )}
      </>
    );
  }

  return (
    <Host
      navStateRequest={{
        selectedScreenKey: selected,
        baseProvenance: provenance,
      }}
      colorScheme={scheme}
      tabBarHidden={hidden}
      ios={{ tabBarControllerMode: "tabBar", tabBarMinimizeBehavior: "never" }}
      onTabSelected={({ nativeEvent }) => {
        setProvenance(nativeEvent.provenance);
        if (nativeEvent.actionOrigin !== "user" || nativeEvent.isRepeated)
          return;
        const index = keys.findIndex(
          (key) => key === nativeEvent.selectedScreenKey,
        );
        if (index >= 0) onChange(index);
      }}
    >
      {keys.map((key) => {
        const { title, symbol } = items[key];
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
            specialEffects={{
              repeatedTabSelection: { scrollToTop: false, popToRoot: false },
            }}
          >
            <SafeAreaView edges={{ bottom: key === "raw" || Boolean(footer) }}>
              {children[key]}
              {selected === key && footer}
            </SafeAreaView>
          </Screen>
        );
      })}
    </Host>
  );
}
