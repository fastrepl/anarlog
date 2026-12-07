import { useMutation, useQuery } from "@tanstack/react-query";
import { useRouter } from "expo-router";
import { useSyncExternalStore } from "react";

import { iosCompanion } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { useSyncHealth } from "@/data/conflicts";
import {
  SettingsError,
  SettingsPage,
  SettingsRow,
} from "@/settings/components";
import { ConnectLibraryRow } from "@/settings/connect-library-row";
import { FieldGroup } from "@/settings/field-group";
import { Button, Switch, Text } from "@/settings/fields";
import { formatStorageBytes, useRecordingStorage } from "@/settings/storage";
import { requestSyncDeviceList } from "@/settings/sync-devices";
import { SyncLog } from "@/settings/sync-log";
import { formatDeviceEnrollmentCode } from "@/sync/device-enrollment";
import {
  cancelMobileSyncEnrollment,
  confirmMobileSyncEnrollmentCode,
  getMobileSyncSnapshot,
  retryMobileSync,
  subscribeMobileSync,
  syncMobileNow,
} from "@/sync/mobile-sync";
import { setCloudSyncOptIn, useCloudSyncOptIn } from "@/sync/opt-in";
import { RecoveryKeyEntry } from "@/sync/recovery-key-entry";
import { syncStatusPresentation } from "@/sync/status-presentation";

export default function SyncSettings() {
  const auth = useAuth();
  const router = useRouter();
  const snapshot = useSyncExternalStore(
    subscribeMobileSync,
    getMobileSyncSnapshot,
    getMobileSyncSnapshot,
  );
  const presentation = syncStatusPresentation(snapshot);
  const verification =
    snapshot.phase === "approval_pending" ? snapshot.verification : null;
  const storage = useRecordingStorage();
  const health = useSyncHealth();
  const data = storage.data?.[0];
  const cloudSyncEnabled = useCloudSyncOptIn(auth.session?.user.id ?? null);
  const showOptIn = !auth.bypass && auth.billing.isPro;
  const optedOut = showOptIn && !cloudSyncEnabled;
  const optIn = useMutation({ mutationFn: setCloudSyncOptIn });
  const sync = useMutation({ mutationFn: syncMobileNow });
  const refresh = useMutation({ mutationFn: auth.refreshBilling });
  const devices = useQuery({
    queryKey: ["sync-devices", auth.session?.user.id],
    queryFn: ({ signal }) =>
      requestSyncDeviceList(auth.session!.access_token, signal),
    enabled: Boolean(auth.session) && !auth.bypass && auth.billing.isPro,
  });
  return (
    <SettingsPage title="Sync & storage">
      <FieldGroup.Section>
        <SettingsRow
          testID="sync-status"
          title={
            !auth.billing.isPro
              ? "Saved on this device"
              : optedOut
                ? "Cloud sync is off"
                : presentation.healthy
                  ? "Synced"
                  : presentation.title
          }
          description={
            !auth.billing.isPro
              ? iosCompanion
                ? "Cloud sync requires Anarlog Pro. Notes on this device are still available."
                : "Cloud sync is available during your Pro trial and with a Pro subscription. Your local notes and recordings are still available."
              : optedOut
                ? "Your notes stay on this device. Turn on cloud sync to keep them end-to-end encrypted across your devices."
                : presentation.description
          }
        />
        {showOptIn && (
          <Switch
            label="Cloud sync"
            value={cloudSyncEnabled}
            disabled={optIn.isPending}
            onValueChange={(value) => optIn.mutate(value)}
          />
        )}
        {!iosCompanion && !auth.bypass && !auth.billing.isPro && (
          <SettingsRow
            title="Explore Anarlog Pro"
            onPress={() => router.push("/settings/pro")}
            testID="explore-pro"
          />
        )}
        {auth.billing.isPro && presentation.detail && (
          <Text>{presentation.detail}</Text>
        )}
        {verification && (
          <>
            <Text
              textStyle={{
                fontSize: 34,
                fontWeight: "700",
                letterSpacing: 4,
                textAlign: "center",
              }}
            >
              {formatDeviceEnrollmentCode(verification.code)}
            </Text>
            {verification.finishing ? (
              <Text>Finishing setup…</Text>
            ) : (
              <>
                {!verification.confirmed && (
                  <Button
                    label="Codes match"
                    onPress={() =>
                      confirmMobileSyncEnrollmentCode(verification.code)
                    }
                  />
                )}
                <Button
                  label="Cancel"
                  variant="outlined"
                  onPress={cancelMobileSyncEnrollment}
                />
              </>
            )}
          </>
        )}
        {showOptIn && cloudSyncEnabled && (
          <SettingsRow
            title="Last successful sync"
            value={
              snapshot.lastSyncAtMs === null
                ? "No completed sync in this session"
                : new Date(snapshot.lastSyncAtMs).toLocaleString()
            }
          />
        )}
        {auth.billing.isPro && snapshot.phase === "ready" && (
          <Button
            label={
              sync.isPending || snapshot.syncingNow ? "Syncing…" : "Sync now"
            }
            disabled={sync.isPending || snapshot.syncingNow}
            onPress={() => sync.mutate()}
          />
        )}
        {snapshot.phase === "not_entitled" && (
          <Button
            label="Refresh plan"
            disabled={refresh.isPending}
            onPress={() => refresh.mutate()}
          />
        )}
        {auth.billing.isPro &&
          [
            "error",
            "device_limit",
            "identity_mismatch",
            "approval_denied",
            "approval_interrupted",
            "approval_cancelled",
          ].includes(snapshot.phase) && (
            <Button label="Try again" onPress={retryMobileSync} />
          )}
        {auth.billing.isPro &&
          [
            "approval_pending",
            "approval_denied",
            "approval_interrupted",
            "approval_cancelled",
          ].includes(snapshot.phase) && <RecoveryKeyEntry />}
        {snapshot.phase === "reauth_required" && (
          <SettingsRow
            title="Sign in again"
            onPress={() => router.push("/settings/account")}
          />
        )}
        <ConnectLibraryRow phase={snapshot.phase} />
        <SettingsError error={optIn.error || sync.error || refresh.error} />
      </FieldGroup.Section>
      <SyncLog />
      {(health.conflictedNotes > 0 ||
        health.awaitingUpdate > 0 ||
        health.tooLarge > 0) && (
        <FieldGroup.Section title="Sync health">
          {health.conflictedNotes > 0 && (
            <SettingsRow
              title={`${health.conflictedNotes} ${
                health.conflictedNotes === 1 ? "note has" : "notes have"
              } a version from another device`}
            />
          )}
          {health.awaitingUpdate > 0 && (
            <SettingsRow
              title={`${health.awaitingUpdate} ${
                health.awaitingUpdate === 1 ? "record is" : "records are"
              } waiting for an app update`}
            />
          )}
          {health.tooLarge > 0 && (
            <SettingsRow
              title={`${health.tooLarge} ${
                health.tooLarge === 1 ? "record is" : "records are"
              } too large to apply`}
            />
          )}
          {health.conflictedNotes > 0 && (
            <FieldGroup.SectionFooter>
              <Text>
                Open the note to keep the version on this device or use the
                other one.
              </Text>
            </FieldGroup.SectionFooter>
          )}
        </FieldGroup.Section>
      )}
      <FieldGroup.Section title="Recordings">
        <SettingsRow
          title="On this device"
          value={
            data
              ? `${data.local_count} · ${formatStorageBytes(data.local_bytes)}`
              : "Loading…"
          }
        />
        <SettingsRow
          title={auth.billing.isPro ? "Waiting to back up" : "Not backed up"}
          value={data ? String(data.pending_count) : "Loading…"}
        />
        <SettingsRow
          title="Saved recordings"
          onPress={() => router.push("/settings/recordings")}
        />
        <FieldGroup.SectionFooter>
          <Text>
            Audio downloads stay on this device. Cloud recordings can be
            downloaded from each note.
          </Text>
        </FieldGroup.SectionFooter>
        <SettingsError error={storage.error} />
      </FieldGroup.Section>
      {!auth.bypass && auth.billing.isPro && (
        <FieldGroup.Section title="Connected devices">
          {devices.data && (
            <Text>{`${devices.data.devices.length} ${devices.data.devices.length === 1 ? "device" : "devices"} connected`}</Text>
          )}
          {devices.isPending ? (
            <Text>Loading devices…</Text>
          ) : devices.error ? (
            <Button label="Try again" onPress={() => void devices.refetch()} />
          ) : (
            devices.data?.devices.map((device) => (
              <SettingsRow
                key={device.deviceFingerprint}
                title={device.deviceName || "Unnamed device"}
              />
            ))
          )}
        </FieldGroup.Section>
      )}
    </SettingsPage>
  );
}
