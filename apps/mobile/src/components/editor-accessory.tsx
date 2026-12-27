import { Ionicons } from "@expo/vector-icons";
import { SymbolView } from "expo-symbols";
import type { ReactNode } from "react";
import { Pressable, ScrollView, Text, View } from "react-native";

import { ControlSize, CornerCurve, Radius, Spacing } from "@/constants/theme";
import type { EditorFormat } from "@/lib/editor-format";
import { createStyleHook, useColors } from "@/settings/theme-provider";

function FormatButton({
  accessibilityLabel,
  disabled,
  format,
  onPress,
  children,
}: {
  accessibilityLabel: string;
  disabled: boolean;
  format: EditorFormat;
  onPress: (format: EditorFormat) => void;
  children: ReactNode;
}) {
  const styles = useStyles();
  return (
    <Pressable
      accessibilityLabel={accessibilityLabel}
      accessibilityRole="button"
      accessibilityState={{ disabled }}
      disabled={disabled}
      hitSlop={2}
      onPress={() => onPress(format)}
      style={({ pressed }) => [
        styles.button,
        disabled && styles.buttonDisabled,
        pressed && styles.buttonPressed,
      ]}
    >
      {children}
    </Pressable>
  );
}

export function EditorAccessory({
  attaching,
  onAttach,
  onFormat,
  onDismiss,
}: {
  attaching: boolean;
  onAttach: () => void;
  onFormat: (format: EditorFormat) => void;
  onDismiss: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  return (
    <View style={styles.toolbar}>
      <View style={[styles.bar, styles.formatting]}>
        <ScrollView
          horizontal
          style={styles.formattingScroll}
          contentContainerStyle={styles.controls}
          keyboardShouldPersistTaps="always"
          showsHorizontalScrollIndicator={false}
        >
          <Pressable
            accessibilityLabel="Attach file"
            accessibilityRole="button"
            disabled={attaching}
            hitSlop={2}
            onPress={onAttach}
            style={({ pressed }) => [
              styles.button,
              attaching && styles.buttonDisabled,
              pressed && styles.buttonPressed,
            ]}
          >
            <Ionicons name="attach-outline" size={22} color={Colors.muted} />
          </Pressable>
          <FormatButton
            accessibilityLabel="Heading"
            disabled={attaching}
            format="heading"
            onPress={onFormat}
          >
            <Text allowFontScaling={false} style={styles.glyph}>
              H
            </Text>
          </FormatButton>
          <FormatButton
            accessibilityLabel="Bold"
            disabled={attaching}
            format="bold"
            onPress={onFormat}
          >
            <Text allowFontScaling={false} style={styles.glyph}>
              B
            </Text>
          </FormatButton>
          <FormatButton
            accessibilityLabel="Italic"
            disabled={attaching}
            format="italic"
            onPress={onFormat}
          >
            <Text
              allowFontScaling={false}
              style={[styles.glyph, { fontStyle: "italic" }]}
            >
              I
            </Text>
          </FormatButton>
          <FormatButton
            accessibilityLabel="Bulleted list"
            disabled={attaching}
            format="bullet"
            onPress={onFormat}
          >
            <Ionicons name="list-outline" size={22} color={Colors.muted} />
          </FormatButton>
          <FormatButton
            accessibilityLabel="Checklist"
            disabled={attaching}
            format="checklist"
            onPress={onFormat}
          >
            <Ionicons name="checkbox-outline" size={22} color={Colors.muted} />
          </FormatButton>
        </ScrollView>
      </View>
      <View style={styles.bar}>
        <Pressable
          accessibilityLabel="Hide keyboard"
          accessibilityRole="button"
          hitSlop={2}
          onPress={onDismiss}
          style={({ pressed }) => [
            styles.dismissButton,
            pressed && styles.buttonPressed,
          ]}
        >
          <SymbolView
            name={{
              ios: "keyboard.chevron.compact.down",
              android: "keyboard_hide",
              web: "keyboard_hide",
            }}
            size={22}
            tintColor={Colors.muted}
            fallback={
              <Ionicons name="chevron-down" size={22} color={Colors.muted} />
            }
          />
        </Pressable>
      </View>
    </View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  toolbar: {
    minHeight: ControlSize.editorAccessory + Spacing.md,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
    paddingHorizontal: Spacing.sm,
    paddingVertical: Spacing.xs,
  },
  bar: {
    borderWidth: 1,
    borderColor: Colors.border,
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.popover,
    boxShadow: `0px 2px 8px ${Colors.shadow}`,
  },
  formatting: { flex: 1 },
  formattingScroll: {
    borderRadius: Radius.pill,
  },
  controls: {
    flexGrow: 1,
    alignItems: "center",
    justifyContent: "space-evenly",
    padding: Spacing.xs - 1,
  },
  button: {
    width: 44,
    height: 44,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: Radius.control,
    borderCurve: CornerCurve.squircle,
  },
  buttonPressed: {
    backgroundColor: Colors.accentSurface,
  },
  buttonDisabled: {
    opacity: 0.45,
  },
  glyph: {
    fontSize: 19,
    fontWeight: "700",
    color: Colors.muted,
  },
  dismissButton: {
    width: ControlSize.editorAccessory - 2,
    height: ControlSize.editorAccessory - 2,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
  },
}));
