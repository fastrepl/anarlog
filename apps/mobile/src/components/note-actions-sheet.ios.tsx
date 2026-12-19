import { Host } from "@expo/ui";
import {
  BottomSheet,
  Button,
  Divider,
  HStack,
  Image,
  Text,
  VStack,
} from "@expo/ui/swift-ui";
import {
  buttonStyle,
  contentShape,
  font,
  foregroundStyle,
  frame,
  padding,
  presentationDragIndicator,
  shapes,
} from "@expo/ui/swift-ui/modifiers";
import { useRef } from "react";

import { Spacing } from "@/constants/theme";
import { useMountEffect } from "@/lib/use-mount-effect";
import { useAppColorScheme, useColors } from "@/settings/theme-provider";

import type { NoteActionsSheetProps } from "./note-actions-sheet";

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
  const Colors = useColors();
  const colorScheme = useAppColorScheme();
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
  const pendingAction = useRef<keyof typeof handlers | null>(null);
  const handlersRef = useRef(handlers);
  handlersRef.current = handlers;

  if (visible && !visibleRef.current) {
    pendingAction.current = null;
  }
  visibleRef.current = visible;

  useMountEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      pendingAction.current = null;
    };
  });

  const actions = [
    { label: "Folder", icon: "folder", key: "selectFolder" as const },
    ...(homeAction
      ? [
          {
            label: homeAction.label,
            icon:
              homeAction.target === "device"
                ? ("iphone" as const)
                : ("cloud" as const),
            key: "moveHome" as const,
          },
        ]
      : []),
    { label: "Export", icon: "square.and.arrow.up", key: "export" as const },
    {
      label: "Version history",
      icon: "clock.arrow.circlepath",
      key: "versionHistory" as const,
    },
    ...(!listening && !hasRecordingHistory
      ? [
          {
            label: "Import recording",
            icon: "icloud.and.arrow.up" as const,
            key: "importRecording" as const,
          },
        ]
      : []),
    {
      label: listening
        ? "Stop listening"
        : hasRecordingHistory
          ? "Resume listening"
          : "Start listening",
      icon: listening ? ("mic.slash" as const) : ("mic" as const),
      key: listening ? ("stopListening" as const) : ("startListening" as const),
    },
    {
      label: "Delete",
      icon: "trash",
      key: "delete" as const,
      destructive: true,
    },
  ] as const;

  return (
    <Host
      style={{ position: "absolute" }}
      pointerEvents="none"
      colorScheme={colorScheme}
    >
      <BottomSheet
        isPresented={visible}
        fitToContents
        onIsPresentedChange={(presented) => {
          if (!presented) onClose();
        }}
        onDismiss={() => {
          if (visibleRef.current) return;
          const action = pendingAction.current;
          pendingAction.current = null;
          if (!action || !mountedRef.current) return;
          handlersRef.current[action]();
        }}
      >
        <VStack
          spacing={0}
          modifiers={[
            frame({ maxWidth: Infinity }),
            padding({
              horizontal: Spacing.md,
              top: Spacing.lg,
              bottom: Spacing.sm,
            }),
            presentationDragIndicator("visible"),
          ]}
        >
          {actions.map((action) => {
            const destructive = "destructive" in action;
            return (
              <VStack key={action.label} spacing={0}>
                {destructive && (
                  <Divider modifiers={[padding({ vertical: Spacing.xs })]} />
                )}
                <Button
                  role={destructive ? "destructive" : "default"}
                  modifiers={[buttonStyle("plain")]}
                  testID={`note-action-${action.key}`}
                  onPress={() => {
                    if (!visible || pendingAction.current) return;
                    pendingAction.current = action.key;
                    onClose();
                  }}
                >
                  <HStack
                    spacing={Spacing.md}
                    modifiers={[
                      padding({ horizontal: Spacing.md, vertical: Spacing.sm }),
                      frame({
                        minHeight: 52,
                        maxWidth: Infinity,
                        alignment: "leading",
                      }),
                      contentShape(shapes.rectangle()),
                      foregroundStyle(
                        destructive ? Colors.destructive : Colors.ink,
                      ),
                    ]}
                  >
                    <Image
                      systemName={action.icon}
                      size={20}
                      modifiers={[frame({ width: 24 })]}
                    />
                    <Text
                      modifiers={[
                        font({
                          textStyle: "callout",
                          weight: "semibold",
                        }),
                      ]}
                    >
                      {action.label}
                    </Text>
                  </HStack>
                </Button>
              </VStack>
            );
          })}
        </VStack>
      </BottomSheet>
    </Host>
  );
}
