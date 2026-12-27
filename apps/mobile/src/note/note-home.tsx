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
  message: `It will be removed from your other devices and stop syncing. Encrypted copies synced earlier can stay in your sync history for a while. AI, transcription and integrations you’ve turned on still use it. If Cloud API is on, a copy it already made can stay on Anarlog’s server until you delete the note or turn off Cloud API.`,
};

export const moveRefusals = {
  attachment_backups: {
    title: `Can’t keep this note only on this ${deviceName}`,
    message: `This note’s recordings or files are in cloud backup. To keep it only on this ${deviceName}, remove them from cloud backup first. You can do that from Anarlog on your computer.`,
  },
  shared: {
    title: `Can’t keep this note only on this ${deviceName}`,
    message: "Stop sharing this note first.",
  },
  not_on_this_device: {
    title: `Can’t keep this note only on this ${deviceName}`,
    message: `Some of this note’s recordings or files aren’t on this ${deviceName}, so it stays in Personal.`,
  },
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
    gap: Spacing.xs,
    marginHorizontal: Spacing.md,
    marginTop: Spacing.xs,
  },
  label: {
    ...Typography.caption,
    color: Colors.muted,
  },
}));
