import { Host, Icon } from "@expo/ui";
import { Button, HStack, Image, Text } from "@expo/ui/swift-ui";
import {
  accessibilityIdentifier,
  accessibilityLabel,
  buttonStyle,
  contentShape,
  controlSize,
  disabled,
  font,
  foregroundStyle,
  frame,
  glassEffect,
  shapes,
  tint,
} from "@expo/ui/swift-ui/modifiers";

import {
  ControlSize,
  LISTENING_CONTROL_HEIGHT,
  Spacing,
} from "@/constants/theme";
import { useAppColorScheme, useColors } from "@/settings/theme-provider";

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

export function GlassStartListeningButton({
  onPress,
}: {
  onPress: () => void;
}) {
  const Colors = useColors();
  const colorScheme = useAppColorScheme();
  return (
    <Host
      matchContents={{ vertical: true }}
      colorScheme={colorScheme}
      style={{ marginHorizontal: Spacing.md, marginBottom: Spacing.xs }}
    >
      <Button
        onPress={onPress}
        modifiers={[
          buttonStyle("glassProminent"),
          controlSize("large"),
          tint(Colors.primary),
          accessibilityIdentifier("start-listening"),
        ]}
      >
        <HStack
          spacing={Spacing.sm}
          modifiers={[
            frame({
              maxWidth: Number.POSITIVE_INFINITY,
              minHeight: LISTENING_CONTROL_HEIGHT - Spacing.md,
            }),
          ]}
        >
          <Image systemName="circle.fill" size={10} color={Colors.accent} />
          <Text
            modifiers={[
              font({ textStyle: "body", weight: "semibold" }),
              foregroundStyle(Colors.primaryForeground),
            ]}
          >
            Start listening
          </Text>
        </HStack>
      </Button>
    </Host>
  );
}
