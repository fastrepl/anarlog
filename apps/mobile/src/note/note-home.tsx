import { Ionicons } from "@expo/vector-icons";
import { Text, View } from "react-native";

import { Spacing, Typography } from "@/constants/theme";
import type { NoteHome } from "@/data/note-homes";
import { createStyleHook, useColors } from "@/settings/theme-provider";

import { deviceName } from "./device-name";

export const deviceHomeName = `This ${deviceName}`;

export function noteHomeName(kind: NoteHome["kind"]): string {
  return kind === "device" ? deviceHomeName : "Personal";
}

export function noteHomeMoveLabel(target: NoteHome["kind"]): string {
  return target === "device"
    ? `Keep on this ${deviceName}`
    : "Move to Personal";
}

export const keepOnDeviceConfirmation = {
  title: `Keep only on this ${deviceName}?`,
  action: `Keep on this ${deviceName}`,
  message: `It will be removed from your other devices and stop syncing. Encrypted copies synced earlier can stay in your sync history for a while.`,
};

export const attachmentBackupsNotice = {
  title: `Can’t keep this note on this ${deviceName} yet`,
  message:
    "It has recordings or files backed up to your account, and notes with backups can’t move yet. Nothing was changed.",
};

export function NoteHomeChip({ home }: { home: NoteHome }) {
  const styles = useStyles();
  const Colors = useColors();
  return (
    <View style={styles.chip} testID="note-home">
      <Ionicons
        name={
          home.kind === "device" ? "phone-portrait-outline" : "cloud-outline"
        }
        size={12}
        color={Colors.muted}
      />
      <Text style={styles.label}>{noteHomeName(home.kind)}</Text>
    </View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  chip: {
    flexDirection: "row",
    alignItems: "center",
    alignSelf: "center",
    gap: Spacing.xs,
    marginBottom: Spacing.xs,
  },
  label: {
    ...Typography.caption,
    color: Colors.muted,
  },
}));
