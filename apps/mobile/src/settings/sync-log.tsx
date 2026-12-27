import { useState, useSyncExternalStore } from "react";

import { useAuth } from "@/auth/context";
import { SettingsRow } from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Button, Text } from "@/settings/fields";
import {
  getMobileSyncActivity,
  getMobileSyncSnapshot,
  subscribeMobileSync,
} from "@/sync/mobile-sync";
import { syncStatusPresentation } from "@/sync/status-presentation";

export function SyncLog() {
  const auth = useAuth();
  const activity = useSyncExternalStore(
    subscribeMobileSync,
    getMobileSyncActivity,
    getMobileSyncActivity,
  );
  const snapshot = useSyncExternalStore(
    subscribeMobileSync,
    getMobileSyncSnapshot,
    getMobileSyncSnapshot,
  );
  const [open, setOpen] = useState(false);
  const entries =
    snapshot.accountUserId === auth.session?.user.id ? activity : [];

  return (
    <FieldGroup.Section title="Sync log">
      <Button
        label={open ? "Hide log" : "Show log"}
        onPress={() => setOpen((value) => !value)}
      />
      {open && entries.length === 0 && (
        <Text variant="detail">No activity yet</Text>
      )}
      {open &&
        entries.map(({ atMs, status }, index) => {
          const presentation = syncStatusPresentation(
            {
              ...status,
              accountUserId: null,
              hasRecoveryKey: false,
              verification: null,
            },
            atMs,
          );
          return (
            <SettingsRow
              key={`${atMs}-${index}`}
              title={presentation.healthy ? "Synced" : presentation.title}
              value={new Date(atMs).toLocaleString()}
              mono
              description={[
                presentation.detail ?? presentation.description,
                `Background ${status.running ? "running" : "stopped"} · Pending ${status.hasUnsentChanges === null ? "unknown" : status.hasUnsentChanges ? "yes" : "no"} · Failures ${status.consecutiveFailures}`,
              ].join("\n")}
            />
          );
        })}
      {open && (
        <FieldGroup.SectionFooter>
          <Text>
            Since the app opened, newest first. Excludes note contents and
            credentials.
          </Text>
        </FieldGroup.SectionFooter>
      )}
    </FieldGroup.Section>
  );
}
