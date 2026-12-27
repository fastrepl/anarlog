import { useRouter } from "expo-router";
import { FlatList, Pressable, Text } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { useAuth } from "@/auth/context";
import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { ACCOUNT_SCOPE_CTE, visibleToAccount } from "@/data/account-scope";
import { useLiveQuery } from "@/db";
import { SettingsHeader } from "@/settings/components";
import { formatStorageBytes } from "@/settings/storage";
import { createStyleHook } from "@/settings/theme-provider";

export default function RecordingStorageScreen() {
  const styles = useStyles();
  const router = useRouter();
  const auth = useAuth();
  const recordings = useLiveQuery<
    { id: string; title: string; size_bytes: number; availability: string },
    { id: string; title: string; size_bytes: number; availability: string }[]
  >({
    mapRows: (rows) => rows,
    sql: `
    WITH ${ACCOUNT_SCOPE_CTE}
    SELECT session.id, session.title, attachment.size_bytes, COALESCE(local.availability, 'absent') AS availability
    FROM session_attachments AS attachment JOIN sessions AS session ON session.id = attachment.session_id
    LEFT JOIN attachment_local_state AS local ON local.attachment_id = attachment.id
    WHERE attachment.source_type = 'session_audio' AND attachment.deleted_at IS NULL AND session.deleted_at IS NULL
      AND ${visibleToAccount("session")}
    ORDER BY session.created_at DESC, session.id DESC
  `,
    params: [auth.session?.user.id ?? null],
  });
  return (
    <SafeAreaView style={styles.page}>
      <SettingsHeader title="Saved recordings" />
      <FlatList
        data={recordings.data ?? []}
        keyExtractor={(item) => item.id}
        contentContainerStyle={styles.list}
        ListEmptyComponent={
          <Text style={[styles.copy, styles.empty]}>
            {recordings.error
              ? "Couldn’t load recordings"
              : recordings.data
                ? "No saved recordings"
                : "Loading…"}
          </Text>
        }
        renderItem={({ item }) => (
          <Pressable
            accessibilityRole="button"
            style={({ pressed }) => [styles.row, pressed && styles.pressed]}
            onPress={() =>
              router.push({ pathname: "/note/[id]", params: { id: item.id } })
            }
          >
            <Text style={styles.rowTitle}>
              {item.title.trim() || "Untitled"}
            </Text>
            <Text style={styles.copy}>
              <Text style={styles.meta}>
                {formatStorageBytes(item.size_bytes)}
              </Text>
              {" · "}
              {item.availability === "present"
                ? "On this device"
                : "Not downloaded"}
            </Text>
          </Pressable>
        )}
      />
    </SafeAreaView>
  );
}

const useStyles = createStyleHook((Colors) => ({
  page: { flex: 1, backgroundColor: Colors.background },
  copy: { ...Typography.caption, color: Colors.muted },
  meta: Typography.meta,
  empty: { paddingHorizontal: Spacing.compact },
  list: { paddingHorizontal: Spacing.md, paddingBottom: Spacing.lg },
  row: {
    minHeight: ControlSize.row,
    justifyContent: "center",
    gap: Spacing.xs,
    paddingHorizontal: Spacing.compact,
    paddingVertical: Spacing.sm,
    borderRadius: Radius.row,
    borderCurve: CornerCurve.squircle,
  },
  rowTitle: { ...Typography.label, color: Colors.ink },
  pressed: { backgroundColor: Colors.accentSurface },
}));
