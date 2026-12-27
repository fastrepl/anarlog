import {
  Button as NativeButton,
  FieldGroup,
  Switch as NativeSwitch,
  Text as NativeText,
} from "@expo/ui";
import { font, foregroundStyle, tint } from "@expo/ui/swift-ui/modifiers";
import type { ComponentProps } from "react";

import { useColors } from "./theme-provider";

export { ListItem, Picker, TextInput } from "@expo/ui";

export const FieldFooter = FieldGroup.SectionFooter;

const variants = {
  label: { font: font({ textStyle: "subheadline", weight: "medium" }) },
  detail: { font: font({ textStyle: "footnote" }), muted: true },
  meta: {
    font: font({ textStyle: "footnote", design: "monospaced" }),
    muted: true,
  },
  code: {
    font: font({
      textStyle: "title2",
      weight: "semibold",
      design: "monospaced",
    }),
  },
};

export function Text({
  variant,
  textStyle,
  modifiers,
  ...props
}: ComponentProps<typeof NativeText> & { variant?: keyof typeof variants }) {
  const Colors = useColors();
  if (!variant)
    return (
      <NativeText {...props} textStyle={textStyle} modifiers={modifiers} />
    );
  const role: { font: ReturnType<typeof font>; muted?: boolean } =
    variants[variant];
  return (
    <NativeText
      {...props}
      textStyle={role.muted ? { color: Colors.muted, ...textStyle } : textStyle}
      modifiers={[role.font, ...(modifiers ?? [])]}
    />
  );
}

export function Button({
  variant = "filled",
  disabled,
  modifiers,
  ...props
}: ComponentProps<typeof NativeButton>) {
  const Colors = useColors();
  return (
    <NativeButton
      {...props}
      variant={variant}
      disabled={disabled}
      modifiers={[
        tint(Colors.primary),
        ...(variant === "filled" && !disabled
          ? [foregroundStyle(Colors.primaryForeground)]
          : []),
        ...(modifiers ?? []),
      ]}
    />
  );
}

export function Switch({
  modifiers,
  ...props
}: ComponentProps<typeof NativeSwitch>) {
  const Colors = useColors();
  return (
    <NativeSwitch
      {...props}
      modifiers={[
        variants.label.font,
        tint(Colors.switchTint),
        ...(modifiers ?? []),
      ]}
    />
  );
}
