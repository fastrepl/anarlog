import { Host, Icon } from "@expo/ui";
import { Button } from "@expo/ui/swift-ui";
import {
  accessibilityIdentifier,
  accessibilityLabel,
  buttonStyle,
  contentShape,
  disabled,
  frame,
  glassEffect,
  shapes,
} from "@expo/ui/swift-ui/modifiers";

import { ControlSize } from "@/constants/theme";
import { useAppColorScheme } from "@/settings/theme-provider";

import type { GlassIconButtonProps } from "./glass-controls";
import { nativeIcons } from "./native-icon";

export function GlassIconButton({
  accessibilityLabel: label,
  color,
  disabled: isDisabled,
  icon,
  iconSize,
  onPress,
  testID,
}: GlassIconButtonProps) {
  const colorScheme = useAppColorScheme();
  return (
    <Host matchContents colorScheme={colorScheme}>
      <Button
        onPress={onPress}
        modifiers={[
          buttonStyle("plain"),
          glassEffect({
            glass: { variant: "regular", interactive: true },
            shape: "circle",
          }),
          accessibilityLabel(label),
          disabled(isDisabled),
          ...(testID ? [accessibilityIdentifier(testID)] : []),
        ]}
      >
        <Icon
          name={nativeIcons[icon]}
          size={iconSize}
          color={color}
          modifiers={[
            frame({ width: ControlSize.default, height: ControlSize.default }),
            contentShape(shapes.rectangle()),
          ]}
        />
      </Button>
    </Host>
  );
}
