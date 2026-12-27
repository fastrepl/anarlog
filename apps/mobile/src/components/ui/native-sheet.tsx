import { BottomSheet, Host, RNHostView } from "@expo/ui";
import type { ReactElement } from "react";
import { View } from "react-native";

import { useAppColorScheme } from "@/settings/theme-provider";

export function NativeSheet({
  visible,
  onClose,
  children,
}: {
  visible: boolean;
  onClose: () => void;
  children: ReactElement;
}) {
  const colorScheme = useAppColorScheme();
  return (
    <Host
      colorScheme={colorScheme}
      style={{ position: "absolute" }}
      pointerEvents="none"
    >
      <BottomSheet
        isPresented={visible}
        onDismiss={onClose}
        snapPoints={["half", "full"]}
      >
        <RNHostView>{visible ? children : <View />}</RNHostView>
      </BottomSheet>
    </Host>
  );
}
