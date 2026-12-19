import { Row, Spacer } from "@expo/ui";
import { useMutation, useQuery } from "@tanstack/react-query";
import { useRouter } from "expo-router";
import { useSyncExternalStore } from "react";

import { iosCompanion } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { useSyncHealth } from "@/data/conflicts";
import {
  useNoteHomes,
  useSetNoteHomeDefault,
  useShowNoteHomes,
} from "@/data/note-homes";
import { deviceName } from "@/note/device-name";
import { noteHomeName } from "@/note/note-home";
import { defaultHomeChoices } from "@/note/note-home-access";
import {
  SettingsError,
  SettingsPage,
  SettingsRow,
} from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Button, Picker, Switch, Text } from "@/settings/fields";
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
  const showHomes = useShowNoteHomes();
  const signedIn = Boolean(auth.session) && !auth.bypass;
  const homes = useNoteHomes(signedIn);
  const setDefaultHome = useSetNoteHomeDefault();
  const defaultHome = homes.data?.find((home) => home.isDefault);
  const defaultChoices = defaultHomeChoices(homes.data ?? [], {
    signedIn,
    pro: showHomes,
  });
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
              ? "Local only"
              : optedOut
                ? "Cloud sync is off"
                : presentation.healthy
                  ? "Synced"
                  : presentation.title
          }
          description={
            !auth.billing.isPro
              ? iosCompanion
                ? "Cloud sync needs Pro."
                : "Cloud sync needs a Pro trial or subscription."
              : optedOut
                ? "Turn on to sync end-to-end encrypted across your devices."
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
          <Text variant="detail">{presentation.detail}</Text>
        )}
        {verification && (
          <>
            <Text variant="code" textStyle={{ textAlign: "center" }}>
              {formatDeviceEnrollmentCode(verification.code)}
            </Text>
            {verification.finishing ? (
              <Text variant="detail">Finishing setup…</Text>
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
            title="Last synced"
            value={
              snapshot.lastSyncAtMs === null
                ? "Not yet this session"
                : new Date(snapshot.lastSyncAtMs).toLocaleString()
            }
            mono={snapshot.lastSyncAtMs !== null}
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
        <SettingsError error={optIn.error || sync.error || refresh.error} />
      </FieldGroup.Section>
      {defaultChoices.length > 0 && defaultHome && (
        <FieldGroup.Section title="Notes">
          <Row alignment="center">
            <Text variant="label">New notes go to</Text>
            <Spacer flexible />
            <Picker
              selectedValue={defaultHome.workspaceId}
              onValueChange={(workspaceId) =>
                setDefaultHome.mutate(workspaceId)
              }
              enabled={!setDefaultHome.isPending}
              testID="note-home-default"
            >
              {defaultChoices.map((home) => (
                <Picker.Item
                  key={home.workspaceId}
                  value={home.workspaceId}
                  label={noteHomeName(home.kind)}
                />
              ))}
            </Picker>
          </Row>
          <FieldGroup.SectionFooter>
            <Text>
              {!showHomes
                ? `Your plan doesn’t include sync. Notes kept only on this ${deviceName} aren’t synced or backed up, though AI, transcription and integrations you’ve turned on still use them. You can set new notes back to Personal; this doesn’t turn on sync or move existing notes.`
                : cloudSyncEnabled
                  ? `Personal notes sync end-to-end encrypted to your devices. Notes kept only on this ${deviceName} aren’t synced or backed up, though AI, transcription and integrations you’ve turned on still use them. Changing this doesn’t move existing notes.`
                  : `Cloud sync is off, so notes aren’t syncing. Notes kept only on this ${deviceName} aren’t synced or backed up, though AI, transcription and integrations you’ve turned on still use them. Changing this doesn’t move existing notes or turn on sync.`}
            </Text>
          </FieldGroup.SectionFooter>
          <SettingsError error={setDefaultHome.error} />
        </FieldGroup.Section>
      )}
      <SyncLog />
      {(health.conflictedNotes > 0 ||
        health.awaitingUpdate > 0 ||
        health.tooLarge > 0) && (
        <FieldGroup.Section title="Sync health">
          {health.conflictedNotes > 0 && (
            <SettingsRow
              title="Version conflicts"
              value={String(health.conflictedNotes)}
              mono
            />
          )}
          {health.awaitingUpdate > 0 && (
            <SettingsRow
              title="Waiting for an app update"
              value={String(health.awaitingUpdate)}
              mono
            />
          )}
          {health.tooLarge > 0 && (
            <SettingsRow
              title="Too large to apply"
              value={String(health.tooLarge)}
              mono
            />
          )}
          {health.conflictedNotes > 0 && (
            <FieldGroup.SectionFooter>
              <Text>Open a note to choose which version to keep.</Text>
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
          mono={Boolean(data)}
        />
        <SettingsRow
          title={auth.billing.isPro ? "Waiting to back up" : "Not backed up"}
          value={data ? String(data.pending_count) : "Loading…"}
          mono={Boolean(data)}
        />
        <SettingsRow
          title="Saved recordings"
          onPress={() => router.push("/settings/recordings")}
        />
        <FieldGroup.SectionFooter>
          <Text>
            Download cloud recordings from each note. Downloads stay on this
            device.
          </Text>
        </FieldGroup.SectionFooter>
        <SettingsError error={storage.error} />
      </FieldGroup.Section>
      {!auth.bypass && auth.billing.isPro && (
        <FieldGroup.Section title="Connected devices">
          {devices.data && (
            <Text variant="meta">{`${devices.data.devices.length} ${devices.data.devices.length === 1 ? "device" : "devices"}`}</Text>
          )}
          {devices.isPending ? (
            <Text variant="detail">Loading…</Text>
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
