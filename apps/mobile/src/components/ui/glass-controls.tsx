import type { NativeIconName } from "./native-icon";

export type GlassIconButtonProps = {
  accessibilityLabel: string;
  color: string;
  disabled: boolean;
  icon: NativeIconName;
  iconSize: number;
  onPress: () => void;
  testID?: string;
};

export type GlassTabsProps = {
  labels: string[];
  selectedIndex: number;
  onChange: (index: number) => void;
};

export function GlassIconButton(_props: GlassIconButtonProps) {
  return null;
}

export function GlassTabs(_props: GlassTabsProps) {
  return null;
}

export function GlassStartListeningButton(_props: { onPress: () => void }) {
  return null;
}
