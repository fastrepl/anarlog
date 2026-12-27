import { Ionicons } from "@expo/vector-icons";
import * as Linking from "expo-linking";
import { useIsFocused, useRouter } from "expo-router";
import { useRef, useState, useSyncExternalStore } from "react";
import {
  Alert,
  Keyboard,
  KeyboardAvoidingView,
  Platform,
  Share,
  Text,
  TextInput,
  View,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import {
  endMobileCapture,
  getMobileCaptureActive,
  subscribeMobileCapture,
} from "@/audio/capture-lifecycle";
import { useSessionRecorder } from "@/audio/use-session-recorder";
import { useAuth } from "@/auth/context";
import { FolderPickerSheet } from "@/components/folder-picker-sheet";
import { ListeningSheet } from "@/components/listening-sheet";
import { NoteActionsSheet } from "@/components/note-actions-sheet";
import { NoteConflictBanner } from "@/components/note-conflict-banner";
import { SessionTranscript } from "@/components/session-transcript";
import { StartListeningButton } from "@/components/start-listening-button";
import { IconButton } from "@/components/ui/icon-button";
import { VersionHistorySheet } from "@/components/version-history-sheet";
import { Spacing, Typography } from "@/constants/theme";
import { useNoteAttachments } from "@/data/note-attachment-catalog";
import { pickAndCatalogNoteAttachment } from "@/data/note-attachments";
import {
  useMoveSessionHome,
  useNoteHomes,
  useSessionNoteHome,
  useShowNoteHomes,
} from "@/data/note-homes";
import { rememberRecentSession } from "@/data/recent-sessions";
import { deleteSession, useSessionDetail } from "@/data/session";
import { sessionView, type SessionViewSelection } from "@/data/session-view";
import {
  loadSessionTranscripts,
  useSessionHasTranscript,
} from "@/data/transcripts";
import { captureAnalytics } from "@/lib/analytics";
import { confirmDestructive } from "@/lib/confirm";
import { captureOperationalError } from "@/lib/error-reporting";
import { useKeyboardVisible } from "@/lib/use-keyboard-visible";
import { useMountEffect } from "@/lib/use-mount-effect";
import { createStyleHook, useColors } from "@/settings/theme-provider";

import { BodyEditor } from "./body-editor";
import { singleLineTitle } from "./note-draft";
import { NoteFiles } from "./note-files";
import {
  keepOnDeviceConfirmation,
  moveRefusals,
  NoteHomeChip,
  noteHomeMoveLabel,
} from "./note-home";
import { visibleNoteHome } from "./note-home-access";
import { NoteSummary } from "./note-summary";
import { NoteTabs } from "./note-tabs";
import {
  runRecordingConsentStart,
  type NoteAutoListenMode,
} from "./recording-consent";
import { RecordingDetails } from "./recording-details";
import { useNoteAudio } from "./use-note-audio";
import { useNoteDraft } from "./use-note-draft";

const TITLE_MAX_SCALE = 1.5;

export function NoteScreen({
  id,
  autoListen,
}: {
  id: string;
  autoListen?: NoteAutoListenMode;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const router = useRouter();
  const auth = useAuth();
  const { data, isLoading } = useSessionDetail(
    id,
    auth.session?.user.id ?? null,
  );
  const noteAttachments = useNoteAttachments(id);
  const showHomes = useShowNoteHomes();
  const signedIn = Boolean(auth.session) && !auth.bypass;
  const homes = useNoteHomes(signedIn);
  const noteHome = useSessionNoteHome(id, signedIn);
  const moveHome = useMoveSessionHome(id);
  const transcriptState = useSessionHasTranscript(id);
  const audio = useNoteAudio(id, transcriptState.data === true);
  const {
    edit: onEdit,
    flush,
    remove,
    snapshot,
    editorReset,
    resetTitle,
    bodyDraft,
    onRestored: handleRestored,
  } = useNoteDraft(id, data);
  const [selection, setSelection] = useState<SessionViewSelection | null>(null);
  const [listening, setListening] = useState(false);
  const [editorFocused, setEditorFocused] = useState(false);
  const [sheet, setSheet] = useState<"actions" | "folders" | "versions" | null>(
    null,
  );
  const mountedRef = useRef(true);
  const multilineTitleRef = useRef<string | null>(null);
  const listeningRequestRef = useRef(false);
  const startedRecordingRef = useRef(false);
  const closeSheet = (name: typeof sheet) =>
    setSheet((current) => (current === name ? null : current));
  const keyboardVisible = useKeyboardVisible();
  const focused = useIsFocused();
  const captureActive = useSyncExternalStore(
    subscribeMobileCapture,
    getMobileCaptureActive,
    getMobileCaptureActive,
  );
  const recorder = useSessionRecorder(id, false);
  const hasRecordingHistory =
    Boolean(audio.data) || transcriptState.data === true;
  const active = listening && recorder.phase !== "saved";
  const { tabs, current, selectedIndex } = sessionView({
    sessionId: id,
    active,
    hasRecordingHistory,
    hasSummary: Boolean(data?.summary),
    hasTranscript: transcriptState.data === true,
    selection,
  });
  const showEmptyNoteCta =
    !active &&
    !editorFocused &&
    !audio.isLoading &&
    !transcriptState.isLoading &&
    !transcriptState.error &&
    data !== null &&
    data.title.trim() === "" &&
    data.noteText.trim() === "" &&
    !data.summary &&
    !hasRecordingHistory &&
    noteAttachments.length === 0;
  const currentHome = visibleNoteHome(noteHome.data, {
    signedIn,
    pro: showHomes,
  });
  const moveTarget =
    currentHome && !active
      ? (homes.data?.find((home) => home.kind !== currentHome.kind) ?? null)
      : null;

  const startListeningWithConsent = async (
    mode: NoteAutoListenMode = "prompt",
    releaseCaptureIfUnstarted = false,
  ): Promise<boolean> => {
    if (!mountedRef.current || listeningRequestRef.current) return false;
    listeningRequestRef.current = true;
    try {
      return await runRecordingConsentStart({
        sessionId: id,
        mode,
        releaseCaptureIfUnstarted,
        accountId: auth.session?.user.id ?? null,
        hasPro: auth.billing.isPro,
        bypass: auth.bypass,
        isMounted: () => mountedRef.current,
        onStart: ({ localOnly, skipAutoSummary }) => {
          startedRecordingRef.current = true;
          setListening(true);
          void recorder.start({ localOnly, skipAutoSummary });
        },
      });
    } finally {
      listeningRequestRef.current = false;
    }
  };

  useMountEffect(() => {
    mountedRef.current = true;
    captureAnalytics("note_opened", { entry_point: "mobile_note" });
    void rememberRecentSession(id, auth.session?.user.id ?? null).catch(
      (error) =>
        captureOperationalError(error, { operation: "recent_session_save" }),
    );
    if (autoListen) {
      void startListeningWithConsent(autoListen, true);
    }
    return () => {
      mountedRef.current = false;
      if (autoListen && !startedRecordingRef.current) {
        endMobileCapture(id);
      }
    };
  });

  const handleBack = async () => {
    await flush();
    await recorder.stop();
    if (router.canGoBack()) router.back();
    else router.replace("/");
  };

  const handleStop = async () => {
    await flush();
    const result = await recorder.stop();
    if (result !== "failed") setListening(false);
  };

  const handleRetryRecording = async () => {
    const result = await recorder.retry();
    if (result === "saved") setListening(false);
  };

  const handleOpenSettings = async () => {
    try {
      await Linking.openSettings();
    } catch (error) {
      captureOperationalError(error, {
        operation: "recording_permission_settings_open",
      });
    }
  };

  const handleAttachFile = async (
    signal: AbortSignal,
  ): Promise<{ markdown: string } | null> => {
    try {
      const result = await pickAndCatalogNoteAttachment(id, signal);
      if (result.status === "cancelled") return null;
      captureAnalytics("file_uploaded", {
        entry_point: "mobile_note_attachment",
        file_type: "attachment",
      });
      return { markdown: result.markdown };
    } catch (error) {
      if (signal.aborted) return null;
      captureOperationalError(error, {
        operation: "note_attachment_import",
      });
      Alert.alert(
        "Couldn’t attach file",
        error instanceof Error ? error.message : undefined,
      );
      return null;
    }
  };

  const handleDelete = async () => {
    const confirmed = await confirmDestructive(
      `Delete "${data?.title || "Untitled"}"?`,
      "Delete",
    );
    if (!confirmed) return;
    await recorder.stop();
    try {
      await remove(() => deleteSession(id));
      if (router.canGoBack()) router.back();
      else router.replace("/");
    } catch (error) {
      captureOperationalError(error, {
        operation: "session_delete",
        tags: { entry_point: "mobile_note" },
      });
    }
  };

  const handleMoveHome = async () => {
    if (!moveTarget || moveHome.isPending) return;
    if (
      moveTarget.kind === "device" &&
      !(await confirmDestructive(
        keepOnDeviceConfirmation.title,
        keepOnDeviceConfirmation.action,
        keepOnDeviceConfirmation.message,
      ))
    ) {
      return;
    }
    await flush();
    try {
      const result = await moveHome.mutateAsync(moveTarget.workspaceId);
      if (result !== "moved") {
        Alert.alert(moveRefusals[result].title, moveRefusals[result].message);
      }
    } catch (error) {
      captureOperationalError(error, { operation: "note_home_move" });
      Alert.alert("Couldn’t move this note", "Nothing was changed. Try again.");
    }
  };

  const handleExport = async () => {
    const current = data;
    if (!current) return;
    const draft = snapshot();
    flush();

    const title = (draft.title ?? current.title).trim() || "Untitled";
    const note = (draft.body ?? current.noteText).trim();
    try {
      const transcripts = await loadSessionTranscripts(id);
      const transcript = transcripts
        .map((segment) => `${segment.speaker}: ${segment.text}`)
        .join("\n\n")
        .trim();
      const sections = [`# ${title}`];
      if (current.summary) {
        sections.push(
          `## ${current.summary.title}\n\n${current.summary.text}`.trim(),
        );
      }
      if (note) sections.push(`## Notes\n\n${note}`);
      if (transcript) sections.push(`## Transcript\n\n${transcript}`);

      await Share.share({
        title,
        message: sections.join("\n\n"),
      });
    } catch (error) {
      captureOperationalError(error, {
        operation: "session_export",
        tags: { entry_point: "mobile_note" },
      });
    }
  };

  const handleStartListening = () => {
    if (
      !active &&
      !audio.isLoading &&
      !transcriptState.isLoading &&
      !transcriptState.error
    ) {
      void startListeningWithConsent();
    }
  };

  const handleMoreActions = () => {
    if (!data) return;
    Keyboard.dismiss();
    setEditorFocused(false);
    setSheet("actions");
  };

  const recordingBar = active && !keyboardVisible && (
    <ListeningSheet
      phase={recorder.phase}
      failure={recorder.failure}
      amplitude={recorder.amplitude}
      durationMs={recorder.durationMs}
      onStop={() => void handleStop()}
      onRetry={() => void handleRetryRecording()}
      onOpenSettings={() => void handleOpenSettings()}
    />
  );

  return (
    <KeyboardAvoidingView
      style={styles.safeArea}
      behavior={Platform.OS === "ios" ? "padding" : undefined}
    >
      <SafeAreaView
        style={styles.safeArea}
        edges={
          Platform.OS === "web" ||
          (Platform.OS === "android" && tabs.length === 1)
            ? undefined
            : ["top", "left", "right"]
        }
      >
        <View style={styles.header}>
          <IconButton
            accessibilityLabel="Back"
            icon="back"
            iconSize={22}
            onPress={() => void handleBack()}
            tone="muted"
          />
          <IconButton
            accessibilityLabel="More actions"
            disabled={!data}
            icon="more"
            iconSize={22}
            onPress={handleMoreActions}
            testID="note-actions"
            tone="muted"
          />
        </View>
        {!isLoading && data ? (
          <TextInput
            key={`${data.id}:${editorReset?.titleToken ?? 0}`}
            accessibilityLabel="Note title"
            style={styles.title}
            defaultValue={editorReset?.title ?? data.title}
            placeholder="Untitled"
            placeholderTextColor={Colors.muted}
            maxFontSizeMultiplier={TITLE_MAX_SCALE}
            multiline
            returnKeyType="done"
            submitBehavior="blurAndSubmit"
            onBlur={() => {
              setEditorFocused(false);
              void flush();
              if (multilineTitleRef.current !== null) {
                resetTitle(multilineTitleRef.current);
                multilineTitleRef.current = null;
              }
            }}
            onChangeText={(text) => {
              const title = singleLineTitle(text);
              multilineTitleRef.current = title === text ? null : title;
              onEdit({ title });
            }}
            onFocus={() => setEditorFocused(true)}
          />
        ) : (
          <View style={styles.title} />
        )}
        {currentHome && <NoteHomeChip home={currentHome} />}

        {!isLoading && data ? (
          <View style={styles.content}>
            <NoteTabs
              key={data.id}
              tabs={tabs}
              selectedIndex={selectedIndex}
              keyboardVisible={keyboardVisible}
              playback={
                current.type === "transcript" &&
                focused &&
                !active &&
                !captureActive &&
                audio.availableLocally &&
                audio.file &&
                audio.data?.localRelativePath
                  ? {
                      sessionId: id,
                      relativePath: audio.data.localRelativePath,
                      uri: audio.file.uri,
                      key: `${audio.file.uri}:${audio.data.createdAt}`,
                    }
                  : null
              }
              footer={
                recordingBar ||
                (showEmptyNoteCta && (
                  <StartListeningButton onPress={handleStartListening} />
                ))
              }
              onChange={(index) => {
                void flush();
                Keyboard.dismiss();
                setEditorFocused(false);
                const view = tabs[index];
                if (view) setSelection({ sessionId: id, active, view });
              }}
            >
              {{
                enhanced: (
                  <NoteSummary
                    sessionId={id}
                    active={active}
                    localOnly={recorder.liveStatus === "local_only"}
                    skipAutoSummary={recorder.skipAutoSummary}
                    visible={current.type === "enhanced"}
                    summary={data.summary}
                    hasTranscript={transcriptState.data === true}
                    audio={audio}
                    onBeforeGenerate={() => flush(true)}
                  />
                ),
                transcript: current.type === "transcript" && (
                  <SessionTranscript
                    sessionId={id}
                    live={
                      active
                        ? {
                            status: recorder.liveStatus,
                            text: recorder.liveTranscript,
                          }
                        : undefined
                    }
                    recordingDetails={
                      !active && (
                        <RecordingDetails
                          sessionId={id}
                          audio={audio}
                          hasTranscript={transcriptState.data}
                        />
                      )
                    }
                  />
                ),
                raw: (
                  <>
                    <NoteFiles sessionId={id} attachments={noteAttachments} />
                    {data.document && !data.plainEditable && (
                      <View style={styles.readOnlyChip}>
                        <Ionicons
                          name="lock-closed-outline"
                          size={12}
                          color={Colors.muted}
                        />
                        <Text style={styles.readOnlyLabel}>
                          Formatted note — edit the body on desktop
                        </Text>
                      </View>
                    )}
                    <NoteConflictBanner
                      sessionId={id}
                      onBeforeRestore={flush}
                      onRestored={handleRestored}
                    />
                    {!data.document ? (
                      <Text style={styles.readOnlyLabel}>
                        Waiting for note content to sync…
                      </Text>
                    ) : (
                      <BodyEditor
                        key={`${data.id}:${editorReset?.bodyToken ?? 0}`}
                        accessoryId={`note-editor-controls-${data.id}`}
                        bodyFormat={bodyDraft?.format ?? data.bodyFormat}
                        value={bodyDraft?.text ?? data.noteText}
                        editable={data.plainEditable}
                        onAttach={handleAttachFile}
                        onChangeText={(body, bodyFormat) =>
                          onEdit({ body, bodyFormat })
                        }
                        onCommit={flush}
                        onFocusChange={setEditorFocused}
                      />
                    )}
                  </>
                ),
              }}
            </NoteTabs>
          </View>
        ) : (
          <SafeAreaView edges={["bottom"]} style={styles.loading}>
            {recordingBar}
          </SafeAreaView>
        )}

        <NoteActionsSheet
          hasRecordingHistory={hasRecordingHistory}
          homeAction={
            moveTarget && {
              label: noteHomeMoveLabel(moveTarget.kind),
              target: moveTarget.kind,
            }
          }
          listening={active}
          onClose={() => closeSheet("actions")}
          onDelete={() => void handleDelete()}
          onExport={() => void handleExport()}
          onMoveHome={() => void handleMoveHome()}
          onSelectFolder={() => setSheet("folders")}
          onImportRecording={audio.importRecording}
          onStartListening={handleStartListening}
          onStopListening={() => void handleStop()}
          onVersionHistory={() => setSheet("versions")}
          visible={sheet === "actions"}
        />

        <FolderPickerSheet
          sessionId={id}
          visible={sheet === "folders"}
          onClose={() => closeSheet("folders")}
        />

        <VersionHistorySheet
          sessionId={id}
          visible={sheet === "versions"}
          onBeforeRestore={flush}
          onClose={() => closeSheet("versions")}
          onRestored={handleRestored}
        />
      </SafeAreaView>
    </KeyboardAvoidingView>
  );
}

const useStyles = createStyleHook((Colors) => ({
  safeArea: {
    flex: 1,
    backgroundColor: Colors.background,
  },
  header: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: Spacing.xs,
    paddingVertical: Spacing.sm,
  },
  loading: {
    flex: 1,
    justifyContent: "flex-end",
  },
  content: {
    flex: 1,
    minHeight: 80,
  },
  title: {
    flexShrink: 1,
    minHeight: Typography.largeTitle.lineHeight,
    maxHeight: Typography.largeTitle.lineHeight * 3,
    marginHorizontal: Spacing.md,
    padding: 0,
    ...Typography.largeTitle,
    color: Colors.ink,
  },
  readOnlyChip: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.xs,
    marginHorizontal: Spacing.md,
    marginTop: Spacing.sm,
  },
  readOnlyLabel: {
    ...Typography.caption,
    color: Colors.muted,
  },
}));
