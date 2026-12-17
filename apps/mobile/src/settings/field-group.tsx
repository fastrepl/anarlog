import { FieldGroup as NativeFieldGroup, Text } from "@expo/ui";
import {
  font,
  foregroundStyle,
  listRowBackground,
  listRowSeparatorTint,
} from "@expo/ui/swift-ui/modifiers";
import type { ComponentProps } from "react";

import { useColors } from "./theme-provider";

function SettingsFieldGroup(props: ComponentProps<typeof NativeFieldGroup>) {
  return <NativeFieldGroup {...props} />;
}

function Section({
  title,
  children,
  modifiers,
  ...props
}: ComponentProps<typeof NativeFieldGroup.Section>) {
  const Colors = useColors();
  return (
    <NativeFieldGroup.Section
      {...props}
      modifiers={[
        listRowBackground(Colors.mutedSurface),
        listRowSeparatorTint(Colors.border),
        ...(modifiers ?? []),
      ]}
    >
      {title && (
        <NativeFieldGroup.SectionHeader>
          <Text
            modifiers={[
              font({ textStyle: "footnote", weight: "medium" }),
              foregroundStyle(Colors.muted),
            ]}
          >
            {title}
          </Text>
        </NativeFieldGroup.SectionHeader>
      )}
      {children}
    </NativeFieldGroup.Section>
  );
}

export const FieldGroup = Object.assign(SettingsFieldGroup, {
  Section,
  SectionHeader: NativeFieldGroup.SectionHeader,
  SectionFooter: NativeFieldGroup.SectionFooter,
});
