import {
  FieldGroup,
  Switch as NativeSwitch,
  Text as NativeText,
} from "@expo/ui";
import { font } from "@expo/ui/swift-ui/modifiers";
import type { ComponentProps } from "react";

import { useColors } from "./theme-provider";

export { Button, ListItem, Picker, TextInput } from "@expo/ui";

export const FieldFooter = FieldGroup.SectionFooter;

// SwiftUI text styles keep Dynamic Type, and SwiftUI can't resolve the RN-only
// "ui-monospace" family, so mono roles use the monospaced design instead.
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

export function Switch({
  modifiers,
  ...props
}: ComponentProps<typeof NativeSwitch>) {
  return (
    <NativeSwitch
      {...props}
      modifiers={[variants.label.font, ...(modifiers ?? [])]}
    />
  );
}
