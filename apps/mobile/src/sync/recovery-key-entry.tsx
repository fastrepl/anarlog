import { useNativeState } from "@expo/ui";
import { useForm } from "@tanstack/react-form";
import { useMutation } from "@tanstack/react-query";
import { useState } from "react";

import { SettingsError } from "@/settings/components";
import { Button, Text, TextInput } from "@/settings/fields";
import { enterMobileSyncRecoveryKey } from "@/sync/mobile-sync";

export function RecoveryKeyEntry() {
  const [open, setOpen] = useState(false);
  const input = useNativeState("");
  const submit = useMutation({ mutationFn: enterMobileSyncRecoveryKey });
  const form = useForm({
    defaultValues: { recoveryKey: "" },
    onSubmit: async ({ value }) => {
      await submit.mutateAsync(value.recoveryKey);
    },
  });
  if (!open) {
    return (
      <Button
        label="Use recovery key instead"
        variant="outlined"
        onPress={() => setOpen(true)}
      />
    );
  }
  return (
    <>
      <Text variant="detail">
        Enter your saved recovery key when another approved device is
        unavailable.
      </Text>
      <TextInput
        value={input}
        placeholder="anarlog-e2ee-v1:…"
        autoCapitalize="none"
        autoCorrect={false}
        editable={!submit.isPending}
        onChangeText={(value) => {
          input.value = value;
          form.setFieldValue("recoveryKey", value);
        }}
        onSubmitEditing={() => {
          void form.handleSubmit().catch(() => {});
        }}
      />
      <form.Subscribe selector={(state) => state.values.recoveryKey}>
        {(recoveryKey) => (
          <Button
            label={submit.isPending ? "Connecting…" : "Use recovery key"}
            disabled={submit.isPending || !recoveryKey.trim()}
            onPress={() => {
              void form.handleSubmit().catch(() => {});
            }}
          />
        )}
      </form.Subscribe>
      <SettingsError error={submit.error} />
    </>
  );
}
