import { Ionicons } from "@expo/vector-icons";
import { useRef } from "react";
import {
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  View,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export type NoteActionsSheetProps = {
  hasRecordingHistory: boolean;
  homeAction: { label: string; target: "personal" | "device" } | null;
  listening: boolean;
  onClose: () => void;
  onDelete: () => void;
  onExport: () => void;
  onImportRecording: () => void;
  onMoveHome: () => void;
  onSelectFolder: () => void;
  onStartListening: () => void;
  onStopListening: () => void;
  onVersionHistory: () => void;
  visible: boolean;
};

export function NoteActionsSheet({
  hasRecordingHistory,
  homeAction,
  listening,
  onClose,
  onDelete,
  onExport,
  onImportRecording,
  onMoveHome,
  onSelectFolder,
  onStartListening,
  onStopListening,
  onVersionHistory,
  visible,
}: NoteActionsSheetProps) {
  const styles = useStyles();
  const Colors = useColors();
  const insets = useSafeAreaInsets();
  const listeningLabel = listening
    ? "Stop listening"
    : hasRecordingHistory
      ? "Resume listening"
      : "Start listening";

  const handlers = {
    selectFolder: onSelectFolder,
    moveHome: onMoveHome,
    export: onExport,
    versionHistory: onVersionHistory,
    importRecording: onImportRecording,
    startListening: onStartListening,
    stopListening: onStopListening,
    delete: onDelete,
  };
  const mountedRef = useRef(true);
  const visibleRef = useRef(visible);
  const pendingActionRef = useRef<keyof typeof handlers | null>(null);
  const frameRef = useRef<number | null>(null);
  const handlersRef = useRef(handlers);
  handlersRef.current = handlers;

  const cancelPendingAction = () => {
    pendingActionRef.current = null;
    if (frameRef.current !== null) {
      cancelAnimationFrame(frameRef.current);
      frameRef.current = null;
    }
  };

  if (visible && !visibleRef.current) {
    cancelPendingAction();
  }
  visibleRef.current = visible;

  useMountEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      cancelPendingAction();
    };
  });

  const flushPendingAction = () => {
    const action = pendingActionRef.current;
    pendingActionRef.current = null;
    if (!action || !mountedRef.current) return;
    handlersRef.current[action]();
  };

  const handleModalDismiss = () => {
    if (visibleRef.current) return;
    flushPendingAction();
  };

  const handleDismiss = () => {
    cancelPendingAction();
    onClose();
  };

  const select = (action: keyof typeof handlers) => {
    if (
      !visible ||
      pendingActionRef.current !== null ||
      frameRef.current !== null
    ) {
      return;
    }
    pendingActionRef.current = action;
    onClose();
    if (Platform.OS !== "ios") {
      frameRef.current = requestAnimationFrame(() => {
        frameRef.current = null;
        flushPendingAction();
      });
    }
  };

  return (
    <Modal
      animationType="slide"
      onDismiss={Platform.OS === "ios" ? handleModalDismiss : undefined}
      onRequestClose={handleDismiss}
      presentationStyle="overFullScreen"
      statusBarTranslucent
      transparent
      visible={visible}
    >
      <View accessibilityViewIsModal style={styles.container}>
        <Pressable
          accessibilityLabel="Dismiss note actions"
          accessibilityRole="button"
          onPress={handleDismiss}
          style={styles.scrim}
        />
        <View
          style={[
            styles.sheet,
            { paddingBottom: Math.max(insets.bottom, Spacing.md) },
          ]}
        >
          <Pressable
            accessibilityLabel="Close note actions"
            accessibilityRole="button"
            hitSlop={8}
            onPress={handleDismiss}
            style={styles.handleTarget}
          >
            <View style={styles.handle} />
          </Pressable>
          <Pressable
            accessibilityRole="button"
            onPress={() => select("selectFolder")}
            testID="note-action-selectFolder"
            style={({ pressed }) => [
              styles.action,
              pressed && styles.actionPressed,
            ]}
          >
            <Ionicons name="folder-outline" size={20} color={Colors.ink} />
            <Text style={styles.actionLabel}>Folder</Text>
            <Ionicons name="chevron-forward" size={18} color={Colors.muted} />
          </Pressable>
          {homeAction && (
            <Pressable
              accessibilityRole="button"
              onPress={() => select("moveHome")}
              testID="note-action-moveHome"
              style={({ pressed }) => [
                styles.action,
                pressed && styles.actionPressed,
              ]}
            >
              <Ionicons
                name={
                  homeAction.target === "device"
                    ? "phone-portrait-outline"
                    : "cloud-outline"
                }
                size={20}
                color={Colors.ink}
              />
              <Text style={styles.actionLabel}>{homeAction.label}</Text>
            </Pressable>
          )}
          <Pressable
            accessibilityRole="button"
            onPress={() => select("export")}
            testID="note-action-export"
            style={({ pressed }) => [
              styles.action,
              pressed && styles.actionPressed,
            ]}
          >
            <Ionicons name="download-outline" size={20} color={Colors.ink} />
            <Text style={styles.actionLabel}>Export</Text>
          </Pressable>
          <Pressable
            accessibilityRole="button"
            onPress={() => select("versionHistory")}
            testID="note-action-versionHistory"
            style={({ pressed }) => [
              styles.action,
              pressed && styles.actionPressed,
            ]}
          >
            <Ionicons name="time-outline" size={20} color={Colors.ink} />
            <Text style={styles.actionLabel}>Version history</Text>
          </Pressable>
          {!listening && !hasRecordingHistory && (
            <Pressable
              accessibilityRole="button"
              onPress={() => select("importRecording")}
              testID="note-action-importRecording"
              style={({ pressed }) => [
                styles.action,
                pressed && styles.actionPressed,
              ]}
            >
              <Ionicons
                name="cloud-upload-outline"
                size={20}
                color={Colors.ink}
              />
              <Text style={styles.actionLabel}>Import recording</Text>
            </Pressable>
          )}
          <Pressable
            accessibilityRole="button"
            onPress={() =>
              select(listening ? "stopListening" : "startListening")
            }
            testID={
              listening
                ? "note-action-stopListening"
                : "note-action-startListening"
            }
            style={({ pressed }) => [
              styles.action,
              pressed && styles.actionPressed,
            ]}
          >
            <Ionicons
              name={listening ? "mic-off-outline" : "mic-outline"}
              size={20}
              color={Colors.ink}
            />
            <Text style={styles.actionLabel}>{listeningLabel}</Text>
          </Pressable>
          <View style={styles.separator} />
          <Pressable
            accessibilityRole="button"
            onPress={() => select("delete")}
            testID="note-action-delete"
            style={({ pressed }) => [
              styles.action,
              pressed && styles.destructivePressed,
            ]}
          >
            <Ionicons
              name="trash-outline"
              size={20}
              color={Colors.alertForeground}
            />
            <Text style={styles.destructiveLabel}>Delete</Text>
          </Pressable>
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
    paddingHorizontal: Spacing.md,
    shadowColor: Colors.ink,
    shadowOffset: { width: 0, height: -4 },
    shadowOpacity: 0.12,
    shadowRadius: 16,
    elevation: 8,
  },
  handle: {
    width: 36,
    height: 4,
    borderRadius: 2,
    backgroundColor: Colors.border,
  },
  handleTarget: {
    height: 28,
    alignItems: "center",
    justifyContent: "center",
  },
  action: {
    minHeight: 52,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.md,
    borderRadius: Radius.control,
    borderCurve: CornerCurve.squircle,
    paddingHorizontal: Spacing.md,
  },
  actionPressed: {
    backgroundColor: Colors.accentSurface,
  },
  actionLabel: {
    flex: 1,
    ...Typography.bodyStrong,
    color: Colors.ink,
  },
  separator: {
    height: StyleSheet.hairlineWidth,
    marginVertical: Spacing.xs,
    backgroundColor: Colors.border,
  },
  destructivePressed: {
    backgroundColor: Colors.alert,
  },
  destructiveLabel: {
    ...Typography.bodyStrong,
    color: Colors.alertForeground,
  },
}));
