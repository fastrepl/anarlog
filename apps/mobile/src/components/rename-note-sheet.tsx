import { useForm } from "@tanstack/react-form";
import { useMutation } from "@tanstack/react-query";
import {
  KeyboardAvoidingView,
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button } from "@/components/ui/button";
import { GlassSurface } from "@/components/ui/glass-surface";
import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import { saveSessionTitle } from "@/data/session";
import { useKeyboardVisible } from "@/lib/use-keyboard-visible";
import { renamedTitle } from "@/note/rename-title";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export function RenameNoteSheet({
  session,
  onClose,
}: {
  session: { id: string; title: string };
  onClose: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const insets = useSafeAreaInsets();
  const keyboardVisible = useKeyboardVisible();
  const rename = useMutation({
    mutationFn: (title: string) => saveSessionTitle(session.id, title),
    onSuccess: onClose,
  });
  const form = useForm({
    defaultValues: { title: session.title },
    onSubmit: ({ value }) => {
      if (rename.isPending || !value.title.trim()) return;
      const title = renamedTitle(value.title, session.title);
      if (title === null) onClose();
      else rename.mutate(title);
    },
  });
  const close = () => {
    if (!rename.isPending) onClose();
  };

  return (
    <Modal
      animationType="slide"
      navigationBarTranslucent
      onRequestClose={close}
      presentationStyle="overFullScreen"
      statusBarTranslucent
      transparent
      visible
    >
      <KeyboardAvoidingView
        behavior={Platform.OS === "ios" ? "padding" : "height"}
        style={styles.container}
      >
        <Pressable
          accessibilityLabel="Cancel rename"
          accessibilityRole="button"
          onPress={close}
          style={styles.scrim}
        />
        <GlassSurface
          accessibilityViewIsModal
          radius={Radius.sheet}
          style={[
            styles.sheet,
            {
              marginBottom: keyboardVisible
                ? Spacing.sm
                : Math.max(insets.bottom, Spacing.sm),
            },
          ]}
        >
          <Text accessibilityRole="header" style={styles.title}>
            Rename note
          </Text>
          <form.Field name="title">
            {(field) => (
              <TextInput
                accessibilityLabel="Note title"
                autoFocus
                editable={!rename.isPending}
                onChangeText={field.handleChange}
                onSubmitEditing={() => void form.handleSubmit()}
                placeholder="Untitled"
                placeholderTextColor={Colors.muted}
                returnKeyType="done"
                selectTextOnFocus
                style={styles.input}
                testID="rename-note-input"
                value={field.state.value}
              />
            )}
          </form.Field>
          {rename.error && (
            <Text accessibilityRole="alert" style={styles.error}>
              Couldn’t rename note
            </Text>
          )}
          <View style={styles.actions}>
            <Button
              label="Cancel"
              disabled={rename.isPending}
              onPress={close}
              size="large"
              style={styles.action}
              variant="secondary"
            />
            <form.Subscribe selector={(state) => state.values.title}>
              {(title) => (
                <Button
                  label="Rename"
                  disabled={!title.trim()}
                  loading={rename.isPending}
                  onPress={() => void form.handleSubmit()}
                  size="large"
                  style={styles.action}
                  testID="rename-note-save"
                />
              )}
            </form.Subscribe>
          </View>
        </GlassSurface>
      </KeyboardAvoidingView>
    </Modal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  container: {
    flex: 1,
    justifyContent: "flex-end",
  },
  scrim: {
    ...StyleSheet.absoluteFill,
    backgroundColor: Colors.scrim,
  },
  sheet: {
    gap: Spacing.md,
    marginHorizontal: Spacing.sm,
    padding: Spacing.lg,
  },
  title: {
    ...Typography.section,
    color: Colors.ink,
  },
  input: {
    ...Typography.body,
    color: Colors.ink,
    backgroundColor: Colors.surface,
    borderRadius: Radius.control,
    borderCurve: CornerCurve.squircle,
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.compact,
  },
  error: {
    ...Typography.caption,
    color: Colors.destructive,
  },
  actions: {
    flexDirection: "row",
    gap: Spacing.sm,
  },
  action: {
    flex: 1,
  },
}));
