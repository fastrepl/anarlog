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

export function GlassIconButton(_props: GlassIconButtonProps) {
  return null;
}

export function GlassIconButtonGroup(_props: {
  buttons: GlassIconButtonProps[];
}) {
  return null;
}

export function GlassStartListeningButton(_props: { onPress: () => void }) {
  return null;
}
