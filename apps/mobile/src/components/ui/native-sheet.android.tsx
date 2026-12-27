import {
  Column,
  Host,
  ModalBottomSheet,
  RNHostView,
  type ModalBottomSheetRef,
} from "@expo/ui/jetpack-compose";
import { fillMaxHeight, padding } from "@expo/ui/jetpack-compose/modifiers";
import { useRef, useState, type ReactElement } from "react";
import { View } from "react-native";

import { Spacing } from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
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
  const sheet = useRef<ModalBottomSheetRef>(null);
  const [mounted, setMounted] = useState(visible);
  if (visible && !mounted) setMounted(true);
  if (!mounted) return null;

  return (
    <Host
      colorScheme={colorScheme}
      style={{ position: "absolute" }}
      pointerEvents="none"
    >
      <ModalBottomSheet ref={sheet} onDismissRequest={onClose}>
        <Column
          modifiers={[padding(Spacing.md, 0, Spacing.md, 0), fillMaxHeight()]}
        >
          <RNHostView>
            {visible ? (
              children
            ) : (
              <ClosingSheet
                hide={async () => sheet.current?.hide()}
                onHidden={() => setMounted(false)}
              />
            )}
          </RNHostView>
        </Column>
      </ModalBottomSheet>
    </Host>
  );
}

function ClosingSheet({
  hide,
  onHidden,
}: {
  hide: () => Promise<void>;
  onHidden: () => void;
}) {
  useMountEffect(() => {
    let cancelled = false;
    void hide().then(() => {
      if (!cancelled) onHidden();
    });
    return () => {
      cancelled = true;
    };
  });
  return <View />;
}
