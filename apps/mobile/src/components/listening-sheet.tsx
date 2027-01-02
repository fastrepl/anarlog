import { Ionicons } from "@expo/vector-icons";
import { ActivityIndicator, Pressable, Text, View } from "react-native";
import { useReducedMotion } from "react-native-reanimated";

import type {
  RecorderFailure,
  RecorderPhase,
} from "@/audio/use-session-recorder";
import { DancingSticks } from "@/components/dancing-sticks";
import { DockColors } from "@/constants/dock-colors";
import {
  ControlSize,
  CornerCurve,
  LISTENING_CONTROL_HEIGHT,
  MonoFont,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import {
  createStyleHook,
  useAppColorScheme,
  useColors,
} from "@/settings/theme-provider";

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
  const dock = DockColors[useAppColorScheme()];
  const reducedMotion = useReducedMotion();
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

  const raised =
    phase === "recording" || phase === "stalled"
      ? dock.live
      : phase === "starting"
        ? dock.record
        : null;
  const ink = raised?.ink ?? Colors.ink;
  const controlInk = raised?.base ?? Colors.primaryForeground;

  return (
    <View
      style={[
        styles.dock,
        raised
          ? {
              backgroundColor: raised.base,
              borderColor: raised.border,
              boxShadow: raised.shadow,
              experimental_backgroundImage: raised.fill,
            }
          : styles.plain,
      ]}
      testID="listening-sheet"
    >
      <View
        accessible
        accessibilityLabel={elapsed ? `${label}, ${elapsed}` : label}
        style={styles.status}
      >
        {phase === "recording" ? (
          reducedMotion ? (
            <Ionicons name="mic-outline" size={18} color={ink} />
          ) : (
            <DancingSticks
              amplitude={amplitude && 0.25 + 0.75 * amplitude}
              color={ink}
              height={20}
              width={23}
              stickWidth={3}
              gap={2}
            />
          )
        ) : phase === "saving" || phase === "starting" ? (
          <ActivityIndicator color={ink} size="small" />
        ) : null}
        <View style={styles.statusText}>
          <Text style={[styles.label, { color: ink }]}>{label}</Text>
          {elapsed && (
            <Text style={[styles.elapsed, { color: ink }]}>{elapsed}</Text>
          )}
        </View>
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
        style={({ pressed }) => [
          styles.control,
          raised && { backgroundColor: raised.ink },
          pressed && styles.pressed,
          phase === "saving" && styles.disabled,
        ]}
      >
        {!permissionDenied && !recoverable && (
          <View style={[styles.stopIcon, { backgroundColor: controlInk }]} />
        )}
        <Text style={[styles.controlText, { color: controlInk }]}>
          {actionLabel}
        </Text>
      </Pressable>
    </View>
  );
}

const useStyles = createStyleHook((Colors) => ({
  dock: {
    minHeight: LISTENING_CONTROL_HEIGHT,
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "flex-end",
    columnGap: Spacing.sm,
    marginHorizontal: Spacing.md,
    marginBottom: Spacing.xs,
    padding: (LISTENING_CONTROL_HEIGHT - ControlSize.default) / 2 - 1,
    paddingLeft: Spacing.md,
    borderWidth: 1,
    borderRadius: LISTENING_CONTROL_HEIGHT / 2,
    borderCurve: CornerCurve.squircle,
  },
  plain: {
    borderColor: Colors.border,
    backgroundColor: Colors.surface,
    boxShadow: `0px 6px 20px ${Colors.shadow}`,
  },
  status: {
    flexGrow: 1,
    flexShrink: 1,
    flexBasis: "60%",
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
    paddingVertical: Spacing.xs,
  },
  statusText: {
    flex: 1,
    flexDirection: "row",
    flexWrap: "wrap",
    columnGap: Spacing.sm,
  },
  label: Typography.bodyStrong,
  elapsed: {
    ...Typography.bodyStrong,
    fontFamily: MonoFont,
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
  pressed: { opacity: 0.7 },
  disabled: { opacity: 0.5 },
  controlText: Typography.bodyStrong,
  stopIcon: {
    width: 12,
    height: 12,
    borderRadius: 2,
  },
}));
