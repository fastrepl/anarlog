import { useMutation, useQuery } from "@tanstack/react-query";
import { useRef, useState, useSyncExternalStore } from "react";
import { Modal, Pressable, StyleSheet, Text, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button } from "@/components/ui/button";
import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
import { createStyleHook } from "@/settings/theme-provider";
import {
  DeviceEnrollmentError,
  formatDeviceEnrollmentCode,
  type PendingDevice,
} from "@/sync/device-enrollment";
import {
  approveMobileSyncDevice,
  denyMobileSyncDevice,
  getMobileSyncSnapshot,
  listMobileSyncPendingDevices,
  reviewMobileSyncDevice,
  subscribeMobileSync,
} from "@/sync/mobile-sync";

const platformNames = {
  macos: "macOS",
  windows: "Windows",
  linux: "Linux",
  ios: "iOS",
  android: "Android",
};

export function DeviceApprovalPrompt({
  accessToken,
  accountUserId,
}: {
  accessToken: string;
  accountUserId: string;
}) {
  const sync = useSyncExternalStore(
    subscribeMobileSync,
    getMobileSyncSnapshot,
    getMobileSyncSnapshot,
  );
  const [dismissed, setDismissed] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [reviewing, setReviewing] = useState<PendingDevice | null>(null);
  const syncing =
    sync.phase === "ready" &&
    sync.hasRecoveryKey &&
    sync.accountUserId === accountUserId;
  const pending = useQuery({
    queryKey: ["sync-pending-devices", accountUserId],
    queryFn: ({ signal }) => listMobileSyncPendingDevices(accessToken, signal),
    enabled: syncing && !reviewing,
    refetchInterval: 5_000,
  });
  const device =
    reviewing ??
    (syncing
      ? pending.data?.find(
          ({ requestId, commitment, approverPublicKey }) =>
            approverPublicKey === null &&
            !dismissed.has(`${requestId}:${commitment}`),
        )
      : undefined);
  if (!device) return null;
  return (
    <DeviceApprovalSheet
      key={device.requestId}
      device={device}
      accessToken={accessToken}
      accountUserId={accountUserId}
      onReview={() => setReviewing(device)}
      onClose={() => {
        setDismissed((current) =>
          new Set(current).add(`${device.requestId}:${device.commitment}`),
        );
        setReviewing(null);
      }}
    />
  );
}

function DeviceApprovalSheet({
  device,
  accessToken,
  accountUserId,
  onReview,
  onClose,
}: {
  device: PendingDevice;
  accessToken: string;
  accountUserId: string;
  onReview: () => void;
  onClose: () => void;
}) {
  const styles = useStyles();
  const insets = useSafeAreaInsets();
  const review = useRef<AbortController | null>(null);
  useMountEffect(() => () => review.current?.abort());
  const verify = useMutation({
    mutationFn: (signal: AbortSignal) =>
      reviewMobileSyncDevice({ accessToken, accountUserId, device, signal }),
  });
  const approve = useMutation({
    mutationFn: (approverKey: string) =>
      approveMobileSyncDevice({
        accessToken,
        accountUserId,
        device,
        approverKey,
      }),
    onSuccess: onClose,
  });
  const deny = useMutation({
    mutationFn: () =>
      denyMobileSyncDevice({ accessToken, requestId: device.requestId }),
    onSuccess: onClose,
  });
  const busy = approve.isPending || deny.isPending;
  const close = () => {
    review.current?.abort();
    onClose();
  };
  const name = device.deviceName?.trim() || "The new device";
  const label = device.platform
    ? `${name} (${platformNames[device.platform]})`
    : name;
  const unverified =
    verify.error instanceof DeviceEnrollmentError &&
    verify.error.code === "unverified";
  const actionError = approve.error ?? deny.error;

  return (
    <Modal
      animationType="slide"
      onRequestClose={close}
      presentationStyle="overFullScreen"
      statusBarTranslucent
      transparent
      visible
    >
      <View accessibilityViewIsModal style={styles.container}>
        <Pressable
          accessibilityLabel="Close device approval"
          accessibilityRole="button"
          disabled={busy}
          onPress={close}
          style={styles.scrim}
        />
        <View
          style={[
            styles.sheet,
            { paddingBottom: Math.max(insets.bottom, Spacing.md) },
          ]}
        >
          {verify.isSuccess ? (
            <View style={styles.header}>
              <Text accessibilityRole="header" style={styles.title}>
                Check the code
              </Text>
              <Text style={styles.body}>
                {`Check that ${name} shows this code.`}
              </Text>
              <Text
                accessibilityLabel={verify.data.code.split("").join(" ")}
                selectable={false}
                style={styles.code}
              >
                {formatDeviceEnrollmentCode(verify.data.code)}
              </Text>
              <Text style={styles.body}>Only approve if the codes match.</Text>
            </View>
          ) : (
            <View style={styles.header}>
              <Text accessibilityRole="header" style={styles.title}>
                {unverified
                  ? "Couldn’t verify this device"
                  : "Approve new device?"}
              </Text>
              <Text style={styles.body}>
                {verify.isPending
                  ? `Waiting for ${name} to show its code…`
                  : verify.error
                    ? unverified
                      ? `Deny this request and start again on ${name}.`
                      : verify.error.message
                    : `${label} asked to sync at ${new Date(
                        device.createdAt,
                      ).toLocaleTimeString([], {
                        hour: "numeric",
                        minute: "2-digit",
                      })}.`}
              </Text>
            </View>
          )}

          {actionError && (
            <Text accessibilityRole="alert" style={styles.error}>
              {actionError.message}
            </Text>
          )}

          <View style={styles.actions}>
            {verify.isSuccess ? (
              <Button
                label="Approve"
                loading={approve.isPending}
                disabled={busy}
                onPress={() => approve.mutate(verify.data.approverKey)}
                size="large"
                variant="primary"
              />
            ) : verify.isIdle ? (
              <>
                <Button
                  label="Continue"
                  onPress={() => {
                    onReview();
                    review.current = new AbortController();
                    verify.mutate(review.current.signal);
                  }}
                  disabled={busy}
                  size="large"
                  variant="primary"
                />
                <Button
                  label="Not now"
                  disabled={busy}
                  onPress={close}
                  size="large"
                  variant="secondary"
                />
              </>
            ) : (
              <Button
                label={verify.isPending ? "Cancel" : "Close"}
                disabled={busy}
                onPress={close}
                size="large"
                variant="secondary"
              />
            )}
            {(verify.isIdle ||
              verify.isPending ||
              verify.isSuccess ||
              unverified) && (
              <Button
                label="Deny"
                loading={deny.isPending}
                disabled={busy}
                onPress={() => {
                  review.current?.abort();
                  deny.mutate();
                }}
                size="large"
                variant="outline"
              />
            )}
          </View>
        </View>
      </View>
    </Modal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  container: {
    flex: 1,
    justifyContent: "flex-end",
  },
  scrim: {
    position: "absolute",
    top: 0,
    right: 0,
    bottom: 0,
    left: 0,
    backgroundColor: Colors.scrim,
  },
  sheet: {
    borderWidth: StyleSheet.hairlineWidth,
    borderBottomWidth: 0,
    borderColor: Colors.border,
    borderTopLeftRadius: Radius.sheet,
    borderTopRightRadius: Radius.sheet,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.background,
    paddingHorizontal: Spacing.lg,
    paddingTop: Spacing.lg,
    shadowColor: Colors.ink,
    shadowOffset: { width: 0, height: -4 },
    shadowOpacity: 0.14,
    shadowRadius: 16,
    elevation: 10,
  },
  header: {
    gap: Spacing.xs,
    paddingBottom: Spacing.md,
  },
  title: {
    ...Typography.section,
    color: Colors.ink,
  },
  body: {
    ...Typography.body,
    color: Colors.muted,
  },
  code: {
    ...Typography.largeTitle,
    color: Colors.ink,
    fontVariant: ["tabular-nums"],
    letterSpacing: 4,
    paddingVertical: Spacing.sm,
    textAlign: "center",
  },
  error: {
    ...Typography.caption,
    color: Colors.destructive,
    marginBottom: Spacing.sm,
  },
  actions: {
    gap: Spacing.sm,
    paddingTop: Spacing.sm,
  },
}));
