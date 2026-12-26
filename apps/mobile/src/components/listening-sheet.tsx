import { ActivityIndicator, Pressable, Text, View } from "react-native";

import type {
  RecorderFailure,
  RecorderPhase,
} from "@/audio/use-session-recorder";
import { DancingSticks } from "@/components/dancing-sticks";
import { GlassSurface } from "@/components/ui/glass-surface";
import {
  ControlSize,
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

function formatDuration(ms: number): string {
  const totalSeconds = Math.floor(ms / 1000);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

function statusLabel(
  phase: RecorderPhase,
  failure: RecorderFailure | null,
): string {
  switch (phase) {
    case "recording":
      return "Listening";
    case "stalled":
      return "Mic interrupted";
    case "saving":
      return "Saving…";
    case "unavailable":
      return failure === "notification_permission_denied"
        ? "Notification access needed"
        : "Microphone access needed";
    case "save_error":
      return "Not saved yet";
    case "error":
      return "Recorder unavailable";
    case "saved":
      return "Recording saved";
    default:
      return "Getting ready…";
  }
}

export function ListeningSheet({
  phase,
  failure,
  amplitude,
  durationMs,
  onStop,
  onRetry,
  onOpenSettings,
}: {
  phase: RecorderPhase;
  failure: RecorderFailure | null;
  amplitude: number;
  durationMs: number;
  onStop: () => void;
  onRetry: () => void;
  onOpenSettings: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const permissionDenied =
    phase === "unavailable" &&
    (failure === "permission_denied" ||
      failure === "notification_permission_denied");
  const recoverable = phase === "save_error" || phase === "error";
  const handlePanelPress = permissionDenied
    ? onOpenSettings
    : recoverable
      ? onRetry
      : onStop;
  const label = statusLabel(phase, failure);
  const elapsed =
    phase === "recording" || phase === "stalled"
      ? formatDuration(durationMs)
      : null;
  const actionLabel = permissionDenied
    ? "Settings"
    : recoverable
      ? "Retry"
      : "Stop";

  return (
    <GlassSurface
      radius={LISTENING_CONTROL_HEIGHT / 2}
      style={styles.dock}
      testID="listening-sheet"
    >
      <View
        accessible
        accessibilityLabel={elapsed ? `${label}, ${elapsed}` : label}
        style={styles.status}
      >
        {phase === "recording" ? (
          <DancingSticks
            amplitude={amplitude}
            color={Colors.accent}
            height={20}
            width={24}
            stickWidth={2}
            gap={2}
          />
        ) : phase === "saving" || phase === "starting" ? (
          <ActivityIndicator color={Colors.muted} size="small" />
        ) : null}
        <Text style={styles.statusText}>{label}</Text>
        {elapsed && <Text style={styles.elapsed}>{elapsed}</Text>}
      </View>
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={
          permissionDenied
            ? "Open recording settings"
            : recoverable
              ? "Recover recording"
              : "Stop listening"
        }
        accessibilityState={{ disabled: phase === "saving" }}
        onPress={handlePanelPress}
        disabled={phase === "saving"}
        testID="listening-action"
        style={({ pressed }) => [styles.control, pressed && styles.pressed]}
      >
        {!permissionDenied && !recoverable && <View style={styles.stopIcon} />}
        <Text style={styles.controlText}>{actionLabel}</Text>
      </Pressable>
    </GlassSurface>
  );
}

const useStyles = createStyleHook((Colors) => ({
  dock: {
    minHeight: LISTENING_CONTROL_HEIGHT,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.md,
    marginHorizontal: Spacing.md,
    marginBottom: Spacing.xs,
    paddingLeft: Spacing.md + Spacing.xs,
    paddingRight: (LISTENING_CONTROL_HEIGHT - ControlSize.default) / 2,
  },
  status: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
  },
  statusText: {
    flexShrink: 1,
    ...Typography.caption,
    color: Colors.muted,
  },
  elapsed: {
    ...Typography.meta,
    color: Colors.ink,
    fontVariant: ["tabular-nums"],
  },
  control: {
    minHeight: ControlSize.default,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    gap: Spacing.sm,
    paddingHorizontal: Spacing.md,
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.primary,
  },
  pressed: { opacity: 0.9 },
  controlText: { ...Typography.bodyStrong, color: Colors.primaryForeground },
  stopIcon: {
    width: 12,
    height: 12,
    borderRadius: 2,
    backgroundColor: Colors.accent,
  },
}));
