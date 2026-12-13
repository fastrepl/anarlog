import { Column, FieldGroup as NativeFieldGroup } from "@expo/ui";
import { LazyColumn, Shape, Surface } from "@expo/ui/jetpack-compose";
import { fillMaxWidth } from "@expo/ui/jetpack-compose/modifiers";
import { Children, isValidElement, type ComponentProps } from "react";

import { Radius, Spacing, Typography } from "@/constants/theme";

import { FieldFooter, Text } from "./fields";
import { useColors } from "./theme-provider";

function SettingsFieldGroup({
  children,
}: ComponentProps<typeof NativeFieldGroup>) {
  return (
    <LazyColumn
      verticalArrangement={{ spacedBy: Spacing.lg }}
      contentPadding={{
        start: Spacing.md,
        end: Spacing.md,
        top: Spacing.md,
        bottom: Spacing.lg,
      }}
    >
      {children}
    </LazyColumn>
  );
}

function Section({
  children,
  title,
}: ComponentProps<typeof NativeFieldGroup.Section>) {
  const Colors = useColors();
  const content = Children.toArray(children);
  const footers = content.filter(
    (child) => isValidElement(child) && child.type === SectionFooter,
  );
  const rows = content.filter(
    (child) => !isValidElement(child) || child.type !== SectionFooter,
  );
  return (
    <Column spacing={Spacing.sm} modifiers={[fillMaxWidth()]}>
      {title && (
        <Text
          textStyle={{ ...Typography.groupLabel, color: Colors.muted }}
          style={{ paddingHorizontal: Spacing.compact }}
        >
          {title}
        </Text>
      )}
      {rows.length > 0 && (
        // Style borders go through integer-dp padding, so a hairline rounds to 0. A 0dp
        // Surface border is Compose's Dp.Hairline: exactly one pixel, like the RN root menu.
        <Surface
          color={Colors.surface}
          shape={Shape.RoundedCorner({
            cornerRadii: {
              topStart: Radius.card,
              topEnd: Radius.card,
              bottomStart: Radius.card,
              bottomEnd: Radius.card,
            },
          })}
          border={{ width: 0, color: Colors.border }}
          modifiers={[fillMaxWidth()]}
        >
          <Column
            spacing={Spacing.xs}
            modifiers={[fillMaxWidth()]}
            style={{
              paddingHorizontal: Spacing.compact,
              paddingVertical: Spacing.sm,
            }}
          >
            {rows}
          </Column>
        </Surface>
      )}
      {footers}
    </Column>
  );
}

function SectionFooter({
  children,
}: ComponentProps<typeof NativeFieldGroup.SectionFooter>) {
  return (
    <Column style={{ paddingHorizontal: Spacing.compact }}>
      <FieldFooter>{children}</FieldFooter>
    </Column>
  );
}

export const FieldGroup = Object.assign(SettingsFieldGroup, {
  Section,
  SectionFooter,
});
