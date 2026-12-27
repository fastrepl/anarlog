import { Column, FieldGroup as NativeFieldGroup, Row } from "@expo/ui";
import {
  HorizontalDivider,
  LazyColumn,
  Shape,
  Surface,
} from "@expo/ui/jetpack-compose";
import {
  defaultMinSize,
  fillMaxWidth,
} from "@expo/ui/jetpack-compose/modifiers";
import { Children, Fragment, isValidElement, type ComponentProps } from "react";

import { ControlSize, Radius, Spacing, Typography } from "@/constants/theme";

import { SettingsError } from "./error";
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
        top: Spacing.sm,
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
    (child) =>
      !isValidElement<{ error?: unknown }>(child) ||
      (child.type !== SectionFooter &&
        (child.type !== SettingsError || Boolean(child.props.error))),
  );
  return (
    <Column spacing={Spacing.compact} modifiers={[fillMaxWidth()]}>
      {title && (
        <Text textStyle={{ ...Typography.section, color: Colors.ink }}>
          {title}
        </Text>
      )}
      {rows.length > 0 && (
        <Surface
          color={Colors.background}
          shape={Shape.RoundedCorner({
            cornerRadii: {
              topStart: Radius.group,
              topEnd: Radius.group,
              bottomStart: Radius.group,
              bottomEnd: Radius.group,
            },
          })}
          border={{ width: 1, color: Colors.border }}
          modifiers={[fillMaxWidth()]}
        >
          <Column modifiers={[fillMaxWidth()]}>
            {rows.map((row, index) => (
              <Fragment key={isValidElement(row) ? row.key : index}>
                {index > 0 && (
                  <HorizontalDivider thickness={1} color={Colors.border} />
                )}
                <Row
                  alignment="center"
                  modifiers={[
                    fillMaxWidth(),
                    defaultMinSize({ minHeight: ControlSize.row }),
                  ]}
                  style={{
                    paddingHorizontal: Spacing.md,
                    paddingVertical: Spacing.sm,
                  }}
                >
                  <Column spacing={Spacing.xs} modifiers={[fillMaxWidth()]}>
                    {row}
                  </Column>
                </Row>
              </Fragment>
            ))}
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
    <Column style={{ paddingHorizontal: Spacing.md }}>
      <FieldFooter>{children}</FieldFooter>
    </Column>
  );
}

export const FieldGroup = Object.assign(SettingsFieldGroup, {
  Section,
  SectionFooter,
});
