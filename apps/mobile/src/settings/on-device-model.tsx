import { Row, Spacer } from "@expo/ui";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { useAuth } from "@/auth/context";
import {
  downloadOnDeviceAssets,
  onDeviceAssetState,
  type OnDeviceAssetState,
} from "@/data/on-device-transcription";
import { retryPendingOnDeviceTranscriptions } from "@/data/transcribe";

import { Button, Text } from "./fields";
import { languageName } from "./languages";
import { usePreferences } from "./preferences";
import { useColors } from "./theme-provider";

function megabytes(bytes: number) {
  return `${Math.max(1, Math.round(bytes / 1_000_000))} MB`;
}

function describeModel(
  assets: OnDeviceAssetState,
  language: string,
  hasPro: boolean,
) {
  switch (assets.status) {
    case "unsupported":
      return `Apple can’t transcribe ${language} on device. ${hasPro ? "Choose Anarlog Pro" : "Set up a provider below"} or change the main language.`;
    case "installed":
      return `${language} model installed`;
    case "downloading": {
      const percent =
        typeof assets.progress === "number"
          ? ` ${Math.floor(assets.progress * 100)}%`
          : "";
      const bytes =
        assets.totalBytes && typeof assets.completedBytes === "number"
          ? ` (${megabytes(assets.completedBytes)} of ${megabytes(assets.totalBytes)})`
          : "";
      return `Downloading ${language} model…${percent}${bytes}`;
    }
    case "not_installed":
      return `Needs Apple’s ${language} speech model. Nothing downloads until you tap Download.`;
  }
}

export function OnDeviceModel() {
  const Colors = useColors();
  const auth = useAuth();
  const queryClient = useQueryClient();
  const code = usePreferences().ai_language;
  const language = languageName(code);
  const download = useMutation({
    mutationFn: () => downloadOnDeviceAssets(code),
    onSuccess: () => void retryPendingOnDeviceTranscriptions(),
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: ["on-device-assets", code] }),
  });
  const assets = useQuery({
    queryKey: ["on-device-assets", code],
    queryFn: () => onDeviceAssetState(code),
    refetchInterval: (query) =>
      download.isPending || query.state.data?.status === "downloading"
        ? 500
        : false,
  });
  const error = download.error?.message ?? assets.data?.error ?? null;
  return (
    <>
      <Row alignment="center">
        <Text variant="label">Model</Text>
        <Spacer flexible />
        <Text variant="detail">Apple speech</Text>
      </Row>
      {assets.isPending ? (
        <Text variant="detail">Checking…</Text>
      ) : assets.error ? (
        <Button label="Try again" onPress={() => void assets.refetch()} />
      ) : (
        <>
          <Text
            variant="detail"
            textStyle={
              assets.data.status === "unsupported"
                ? { color: Colors.alertForeground }
                : undefined
            }
          >
            {describeModel(assets.data, language, auth.billing.isPro)}
          </Text>
          {error && assets.data.status === "not_installed" && (
            <Text
              variant="detail"
              textStyle={{ color: Colors.alertForeground }}
            >
              {error}
            </Text>
          )}
          {assets.data.status === "not_installed" && (
            <Row>
              <Button
                label={
                  assets.data.totalBytes
                    ? `Download (${megabytes(assets.data.totalBytes)})`
                    : "Download"
                }
                disabled={download.isPending}
                onPress={() => download.mutate()}
              />
            </Row>
          )}
        </>
      )}
    </>
  );
}
