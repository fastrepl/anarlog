import { useForm, useStore } from "@tanstack/react-form";
import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { ScrollView, Text, TextInput, View } from "react-native";

import { Button } from "@/components/ui/button";
import { PanelModal } from "@/components/ui/panel-modal";
import {
  ControlSize,
  CornerCurve,
  HEADING_MAX_SCALE,
  MonoFont,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { saveSessionTitle } from "@/data/session";
import { renamedTitle } from "@/note/rename-title";
import { createStyleHook, useColors } from "@/settings/theme-provider";

const ACTION_MAX_SCALE = 2;

export function RenameNoteSheet({
  session,
  onClose,
}: {
  session: { id: string; title: string };
  onClose: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const [focused, setFocused] = useState(false);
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
  const title = useStore(form.store, (state) => state.values.title);
  const close = () => {
    if (!rename.isPending) onClose();
  };

  return (
    <PanelModal
      header={
        <Text
          accessibilityRole="header"
          maxFontSizeMultiplier={HEADING_MAX_SCALE}
          style={styles.title}
        >
          Rename note
        </Text>
      }
      onClose={close}
      placement="bottom"
      swipeToClose={
        !rename.isPending && renamedTitle(title, session.title) === null
      }
    >
      <ScrollView
        bounces={false}
        contentContainerStyle={styles.content}
        keyboardShouldPersistTaps="handled"
      >
        <form.Field name="title">
          {(field) => (
            <TextInput
              accessibilityLabel="Note title"
              autoFocus
              editable={!rename.isPending}
              onBlur={() => setFocused(false)}
              onChangeText={field.handleChange}
              onFocus={() => setFocused(true)}
              onSubmitEditing={() => void form.handleSubmit()}
              placeholder="Untitled"
              placeholderTextColor={Colors.muted}
              returnKeyType="done"
              selectTextOnFocus
              style={[styles.input, focused && styles.inputFocused]}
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
            maxFontSizeMultiplier={ACTION_MAX_SCALE}
            onPress={close}
            size="large"
            style={styles.action}
            variant="outline"
          />
          <Button
            label="Rename"
            disabled={!title.trim()}
            loading={rename.isPending}
            maxFontSizeMultiplier={ACTION_MAX_SCALE}
            onPress={() => void form.handleSubmit()}
            size="large"
            style={styles.action}
            testID="rename-note-save"
          />
        </View>
      </ScrollView>
    </PanelModal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  content: {
    gap: Spacing.md,
    padding: Spacing.md,
  },
  title: {
    ...Typography.section,
    fontFamily: MonoFont,
    fontWeight: "500",
    paddingTop: Spacing.sm,
    paddingHorizontal: Spacing.md,
    textAlign: "center",
    color: Colors.ink,
  },
  input: {
    minHeight: ControlSize.large,
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.sm,
    ...Typography.body,
    lineHeight: undefined,
    borderWidth: 1,
    borderColor: Colors.input,
    borderRadius: Radius.control,
    borderCurve: CornerCurve.squircle,
    color: Colors.ink,
  },
  inputFocused: {
    borderColor: Colors.ring,
  },
  error: {
    ...Typography.caption,
    textAlign: "center",
    color: Colors.alertForeground,
  },
  actions: {
    flexDirection: "row",
    gap: Spacing.sm,
  },
  action: {
    flex: 1,
    paddingHorizontal: Spacing.sm,
  },
}));
