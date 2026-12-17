import { Column, Icon, Row, Spacer, useNativeState } from "@expo/ui";
import { useForm } from "@tanstack/react-form";
import {
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { useFocusEffect, useRouter } from "expo-router";
import { useCallback, useRef, useState } from "react";
import { Linking } from "react-native";

import { ProRequiredError } from "@/auth/billing";
import { iosCompanion } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { Spacing } from "@/constants/theme";
import { isOnDeviceTranscriptionAvailable } from "@/data/on-device-transcription";
import { FieldGroup } from "@/settings/field-group";
import { Button, ListItem, Text, TextInput } from "@/settings/fields";

import { SettingsPage } from "./components";
import { OnDeviceModel } from "./on-device-model";
import { createProviderAutosave } from "./provider-autosave";
import { ProviderIcon } from "./provider-icon";
import { ProviderModelPicker } from "./provider-model-picker";
import { ProviderPicker } from "./provider-picker";
import {
  readProviderConfig,
  readProviderSetup,
  readProviderStatus,
  removeProviderKey,
  saveProviderConfig,
  saveProviderConnection,
  saveProviderSetup,
} from "./providers";
import {
  activeTranscriptionConfig,
  defaultProviderConfig,
  isBuiltInProvider,
  isOAuthSubscriptionProvider,
  ON_DEVICE_TRANSCRIPTION_PROVIDER,
  providersFor,
  type ProviderConfig,
  type ProviderKind,
} from "./providers-model";
import { SubscriptionConnect } from "./subscription-connect";
import { useColors } from "./theme-provider";

export function ProviderSettings({ kind }: { kind: ProviderKind }) {
  const auth = useAuth();
  const account = auth.session?.user.id ?? null;
  const canUseAnarlog = auth.billing.isPro || auth.bypass;
  const config = useQuery({
    queryKey: ["provider", account, kind],
    queryFn: () => readProviderConfig(account, kind),
  });
  return (
    <SettingsPage
      title={kind === "stt" ? "Transcription provider" : "Summary provider"}
    >
      {config.isPending ? (
        <Text variant="detail">Loading…</Text>
      ) : config.error ? (
        <Button label="Try again" onPress={() => void config.refetch()} />
      ) : (
        <ProviderForm
          key={`${account}:${kind}:${canUseAnarlog}`}
          kind={kind}
          account={account}
          canUseAnarlog={canUseAnarlog}
          config={config.data}
        />
      )}
    </SettingsPage>
  );
}

function ProviderForm({
  kind,
  account,
  canUseAnarlog,
  config,
}: {
  kind: ProviderKind;
  account: string | null;
  canUseAnarlog: boolean;
  config: ProviderConfig;
}) {
  const Colors = useColors();
  const router = useRouter();
  const queryClient = useQueryClient();
  const onDeviceAvailable =
    kind === "stt" && isOnDeviceTranscriptionAvailable();
  const activeProvider =
    kind === "stt"
      ? activeTranscriptionConfig(config, { canUseAnarlog, onDeviceAvailable })
          .provider
      : config.provider;
  const definitions = providersFor(kind).filter(
    ({ id }) => !isBuiltInProvider(id),
  );
  const setups = useQueries({
    queries: definitions.map(({ id }) => ({
      queryKey: ["provider-setup", account, kind, id],
      queryFn: () => readProviderStatus(account, kind, id),
    })),
  });
  const [expanded, setExpanded] = useState<string | null>(null);
  const [selectedProvider, setSelectedProvider] = useState(activeProvider);
  const selectedProviderRef = useRef(activeProvider);
  const modelDrafts = useRef<Record<string, string>>({});
  const selectedSetup =
    setups[definitions.findIndex(({ id }) => id === selectedProvider)];
  const configuredIds = new Set(
    setups.flatMap(({ data }) =>
      data?.isConfigured ? [data.config.provider] : [],
    ),
  );
  const providerOptions = providersFor(kind).filter(
    ({ id }) =>
      id === "anarlog" ||
      (id === ON_DEVICE_TRANSCRIPTION_PROVIDER && onDeviceAvailable) ||
      configuredIds.has(id),
  );
  const visibleProvider = providerOptions.some(
    ({ id }) => id === selectedProvider,
  )
    ? selectedProvider
    : "";
  const select = useMutation({
    scope: { id: `provider-settings:${account}:${kind}` },
    mutationFn: async ({
      provider,
      model,
    }: {
      provider: string;
      model?: string;
    }) => {
      if (provider === "anarlog" && !canUseAnarlog)
        throw new ProRequiredError();
      const setup = await readProviderSetup(account, kind, provider);
      const save =
        selectedProviderRef.current === provider
          ? saveProviderConfig
          : saveProviderSetup;
      await save(account, kind, {
        ...setup,
        model: model?.trim() || setup.model,
      });
    },
    onSuccess: async () => {
      await queryClient.invalidateQueries({
        queryKey: ["provider", account, kind],
      });
      await queryClient.invalidateQueries({
        queryKey: ["provider-setup", account, kind],
      });
    },
    onError: (error) => {
      if (error instanceof ProRequiredError) {
        selectedProviderRef.current = activeProvider;
        setSelectedProvider(activeProvider);
        if (!iosCompanion) router.push("/settings/pro");
      }
    },
  });
  const cloudLockedOnIos = iosCompanion && !canUseAnarlog;
  return (
    <>
      <FieldGroup.Section>
        <Row alignment="center">
          <Text variant="label">Provider</Text>
          <Spacer flexible />
          <ProviderPicker
            providers={providerOptions}
            selectedValue={visibleProvider}
            enabled={!select.isPending}
            onValueChange={(provider) => {
              if (!providerOptions.some(({ id }) => id === provider)) return;
              if (!modelDrafts.current[provider]?.trim())
                delete modelDrafts.current[provider];
              selectedProviderRef.current = provider;
              setSelectedProvider(provider);
              setExpanded(isBuiltInProvider(provider) ? null : provider);
              select.mutate({ provider, model: modelDrafts.current[provider] });
            }}
          />
        </Row>
        {!visibleProvider ? (
          <Text variant="detail">Choose a configured provider.</Text>
        ) : selectedProvider === ON_DEVICE_TRANSCRIPTION_PROVIDER ? (
          <OnDeviceModel />
        ) : selectedProvider === "anarlog" ? (
          <Row alignment="center">
            <Text variant="label">Model</Text>
            <Spacer flexible />
            <Text variant="detail">Automatic</Text>
          </Row>
        ) : selectedSetup?.data ? (
          <ProviderModelPicker
            key={selectedProvider}
            account={account}
            kind={kind}
            config={selectedSetup.data.config}
            model={
              modelDrafts.current[selectedProvider] ??
              selectedSetup.data.config.model
            }
            hasKey={selectedSetup.data.hasKey}
            onChange={(model) => {
              modelDrafts.current[selectedProvider] = model;
            }}
            onSave={(model) =>
              select.mutate({ provider: selectedProvider, model })
            }
          />
        ) : selectedSetup?.error ? (
          <Button
            label="Try again"
            onPress={() => void selectedSetup.refetch()}
          />
        ) : (
          <Text variant="detail">Loading…</Text>
        )}
        <FieldGroup.SectionFooter>
          <Text
            textStyle={
              select.error instanceof Error
                ? { color: Colors.alertForeground }
                : undefined
            }
          >
            {cloudLockedOnIos &&
            (select.error instanceof ProRequiredError ||
              selectedProvider === "anarlog")
              ? onDeviceAvailable
                ? "Needs Pro. Choose On device or set up a provider below."
                : "Needs Pro. Set up a provider below."
              : select.error instanceof Error
                ? select.error.message
                : selectedProvider === ON_DEVICE_TRANSCRIPTION_PROVIDER
                  ? "Transcribes on this iPhone after recording. Audio stays on the device, with no live transcript."
                  : selectedProvider === "anarlog"
                    ? "Included with Pro. No API key needed."
                    : "Set up connections below."}
          </Text>
        </FieldGroup.SectionFooter>
      </FieldGroup.Section>
      <FieldGroup.Section title="Configure providers">
        {definitions.map((provider, index) => {
          const setup = setups[index];
          const active =
            config.provider === provider.id && setup.data?.isConfigured;
          const open = expanded === provider.id;
          const status = active
            ? "Active"
            : setup.data?.hasKey
              ? isOAuthSubscriptionProvider(provider.id)
                ? "Connected"
                : "Key saved"
              : null;
          return (
            <Column key={provider.id} spacing={Spacing.md}>
              <ListItem
                leading={<ProviderIcon provider={provider.id} />}
                onPress={() => setExpanded(open ? null : provider.id)}
                supportingText={
                  status ? <Text variant="detail">{status}</Text> : undefined
                }
                trailing={
                  <Icon
                    name={
                      open
                        ? Icon.select({
                            ios: "chevron.down",
                            android:
                              import("@expo/material-symbols/keyboard_arrow_down.xml"),
                          })
                        : Icon.select({
                            ios: "chevron.right",
                            android:
                              import("@expo/material-symbols/chevron_right.xml"),
                          })
                    }
                    size={14}
                    color={Colors.muted}
                  />
                }
              >
                <Text variant="label">{provider.name}</Text>
              </ListItem>
              {setup.isPending ? (
                open && <Text variant="detail">Loading…</Text>
              ) : setup.error ? (
                open && (
                  <Button
                    label="Try again"
                    onPress={() => void setup.refetch()}
                  />
                )
              ) : isOAuthSubscriptionProvider(provider.id) ? (
                open && (
                  <SubscriptionConnect
                    key={provider.id}
                    provider={provider.id}
                    account={account}
                    connected={setup.data.hasKey}
                    verificationError={setup.data.verificationError}
                    onSaved={() => {
                      if (selectedProviderRef.current === provider.id)
                        select.mutate({ provider: provider.id });
                    }}
                  />
                )
              ) : (
                <ProviderFields
                  key={provider.id}
                  account={account}
                  kind={kind}
                  config={setup.data.config}
                  hasKey={setup.data.hasKey}
                  verificationError={setup.data.verificationError}
                  open={open}
                  onSaved={() => {
                    if (selectedProviderRef.current === provider.id) {
                      select.mutate({
                        provider: provider.id,
                        model: modelDrafts.current[provider.id],
                      });
                    }
                  }}
                />
              )}
            </Column>
          );
        })}
        <FieldGroup.SectionFooter>
          <Text>Saves automatically. Credentials stay on this device.</Text>
        </FieldGroup.SectionFooter>
      </FieldGroup.Section>
    </>
  );
}

function ProviderFields({
  kind,
  account,
  config,
  hasKey,
  verificationError,
  open,
  onSaved,
}: {
  kind: ProviderKind;
  account: string | null;
  config: ProviderConfig;
  hasKey: boolean;
  verificationError?: string;
  open: boolean;
  onSaved: () => void;
}) {
  const Colors = useColors();
  const queryClient = useQueryClient();
  const key = useNativeState("");
  const apiKey = useRef("");
  const baseUrl = useNativeState(config.baseUrl);
  const invalidate = async () => {
    await queryClient.invalidateQueries({
      queryKey: ["provider-setup", account, kind, config.provider],
    });
    await queryClient.invalidateQueries({
      queryKey: ["provider", account, kind],
    });
    void queryClient.resetQueries({
      queryKey: ["provider-models", account, kind, config.provider],
    });
  };
  const save = useMutation({
    gcTime: 0,
    scope: { id: `provider-settings:${account}:${kind}` },
    mutationFn: async (draft: { config: ProviderConfig; apiKey: string }) => {
      await queryClient.cancelQueries({
        queryKey: ["provider-models", account, kind, config.provider],
      });
      await saveProviderConnection(account, kind, draft.config, draft.apiKey);
    },
    onSuccess: async () => {
      await invalidate();
      onSaved();
    },
  });
  const [autosave] = useState(() =>
    createProviderAutosave(kind, save.mutate, { connectionOnly: true }),
  );
  useFocusEffect(useCallback(() => () => autosave.flush(), [autosave]));
  const remove = useMutation({
    scope: { id: `provider-settings:${account}:${kind}` },
    mutationFn: async () => {
      await queryClient.cancelQueries({
        queryKey: ["provider-models", account, kind, config.provider],
      });
      await removeProviderKey(account, kind, config.provider);
    },
    onSuccess: async () => {
      save.reset();
      await invalidate();
    },
  });
  const browser = useMutation({
    mutationFn: () =>
      Linking.openURL(
        "https://www.kimi.com/en/help/kimi-code/membership-guide",
      ),
  });
  const form = useForm({
    defaultValues: { baseUrl: config.baseUrl },
  });
  const scheduleSave = () => {
    if (remove.isPending) return;
    autosave.schedule(
      { ...config, ...form.state.values },
      apiKey.current,
      hasKey,
    );
  };
  if (!open) return null;
  return (
    <Column spacing={Spacing.md} style={{ paddingBottom: Spacing.sm }}>
      {config.provider === "scaleway" && (
        <Text variant="detail">
          {kind === "stt"
            ? "Anarlog uses your key to list models at api.scaleway.ai. After recording, Scaleway receives audio, language and dictionary terms. Mobile uploads are limited to 25 MB (about 13 minutes of recording)."
            : "Anarlog uses your key to list models at api.scaleway.ai. For summaries and titles, Scaleway receives notes, transcripts and speaker names."}
        </Text>
      )}
      {config.provider === "kimi_code" && (
        <Column spacing={Spacing.sm}>
          <Text variant="detail">
            Use the API key from your Kimi Code membership.
          </Text>
          <Button
            label="Open Kimi Code"
            variant="text"
            disabled={browser.isPending}
            onPress={() => browser.mutate()}
          />
        </Column>
      )}
      <Row alignment="center" spacing={Spacing.sm}>
        <Icon
          name={Icon.select({
            ios: "key",
            android: import("@expo/material-symbols/key.xml"),
          })}
          size={18}
          color={Colors.muted}
          style={{ width: 20 }}
        />
        <TextInput
          value={key}
          placeholder={hasKey ? "Key saved · type to replace" : "API key"}
          secureTextEntry
          autoCapitalize="none"
          autoCorrect={false}
          editable={!remove.isPending}
          onBlur={autosave.flush}
          onSubmitEditing={autosave.flush}
          onChangeText={(value) => {
            key.value = value;
            apiKey.current = value;
            scheduleSave();
          }}
        />
      </Row>
      {!defaultProviderConfig(kind, config.provider).baseUrl && (
        <Row alignment="center" spacing={Spacing.sm}>
          <Icon
            name={Icon.select({
              ios: "link",
              android: import("@expo/material-symbols/link.xml"),
            })}
            size={18}
            color={Colors.muted}
            style={{ width: 20 }}
          />
          <TextInput
            value={baseUrl}
            placeholder="HTTPS base URL"
            autoCapitalize="none"
            autoCorrect={false}
            editable={!remove.isPending}
            onBlur={autosave.flush}
            onSubmitEditing={autosave.flush}
            onChangeText={(value) => {
              baseUrl.value = value;
              form.setFieldValue("baseUrl", value);
              scheduleSave();
            }}
          />
        </Row>
      )}
      {hasKey && (
        <Row>
          <Button
            label="Remove key"
            variant="text"
            disabled={remove.isPending}
            onPress={() => {
              autosave.cancel();
              key.value = "";
              apiKey.current = "";
              remove.mutate();
            }}
          />
        </Row>
      )}
      {save.isPending && <Text variant="detail">Verifying…</Text>}
      {(save.error || remove.error || browser.error) && (
        <Text variant="detail" textStyle={{ color: Colors.alertForeground }}>
          {(save.error || remove.error || browser.error)?.message}
        </Text>
      )}
      {!save.isPending && !save.error && verificationError && (
        <Row>
          <Text variant="detail" textStyle={{ color: Colors.alertForeground }}>
            {verificationError}
          </Text>
          <Button
            label="Retry"
            variant="text"
            onPress={() => save.mutate({ config, apiKey: apiKey.current })}
          />
        </Row>
      )}
    </Column>
  );
}
