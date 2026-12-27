import { useMutation } from "@tanstack/react-query";
import { useNavigation, useRouter } from "expo-router";
import { useRef, useState } from "react";
import { Platform, RefreshControl, Text, View } from "react-native";
import Animated, {
  Easing,
  ReduceMotion,
  useAnimatedReaction,
  useAnimatedScrollHandler,
  useAnimatedStyle,
  useReducedMotion,
  useSharedValue,
  withSpring,
  withTiming,
} from "react-native-reanimated";
import {
  SafeAreaView,
  useSafeAreaInsets,
} from "react-native-safe-area-context";
import { scheduleOnRN } from "react-native-worklets";

import { useAuth } from "@/auth/context";
import { ActionButtonCard } from "@/components/action-button-card";
import { SearchPalette } from "@/components/search-palette";
import {
  SessionActionSheets,
  type SessionSheet,
} from "@/components/session-action-sheets";
import { SessionCard, type SessionActions } from "@/components/session-card";
import { StartListeningButton } from "@/components/start-listening-button";
import { Button } from "@/components/ui/button";
import { IconButton } from "@/components/ui/icon-button";
import { UserAvatarButton } from "@/components/user-avatar";
import {
  ControlSize,
  LISTENING_CONTROL_HEIGHT,
  MonoFont,
  Spacing,
  Typography,
} from "@/constants/theme";
import { createSession, deleteSession } from "@/data/session";
import { useSidebarItemPreferences } from "@/data/sidebar-preferences";
import { useTimelineSessions, type TimelineSession } from "@/data/timeline";
import { confirmDestructive } from "@/lib/confirm";
import { captureOperationalError } from "@/lib/error-reporting";
import { scrollVisibility } from "@/lib/scroll-visibility";
import { autoListenParamForDecision } from "@/note/recording-consent";
import {
  deviceHasActionButton,
  dismissActionButtonCard,
  useActionButtonSetup,
} from "@/quick-actions/action-button-setup";
import { requestAiDataSharingConsent } from "@/settings/ai-consent";
import { createStyleHook, useColors } from "@/settings/theme-provider";
import { syncMobileNow } from "@/sync/mobile-sync";

const MODAL_SETTLE_MS = 700;
const headingFont = { fontFamily: MonoFont, fontWeight: "500" } as const;
const HEADER_HEIGHT = ControlSize.default + Spacing.sm + Spacing.md;

export default function HomeScreen() {
  const styles = useStyles();
  const Colors = useColors();
  const router = useRouter();
  const navigation = useNavigation();
  const auth = useAuth();
  const { items, isLoading, error, hasMore, loadMore, retry } =
    useTimelineSessions(auth.session?.user.id ?? null);
  const sidebarPreferences = useSidebarItemPreferences();
  const insets = useSafeAreaInsets();
  const reducedMotion = useReducedMotion();
  const [searching, setSearching] = useState(false);
  const [sessionSheet, setSessionSheet] = useState<SessionSheet>(null);
  const refresh = useMutation({ mutationFn: syncMobileNow });
  const actionButtonSetup = useActionButtonSetup();
  const showActionButtonCard =
    deviceHasActionButton &&
    actionButtonSetup.data !== undefined &&
    !actionButtonSetup.data.cardDismissed;
  const [buttonHeight, setButtonHeight] = useState(
    LISTENING_CONTROL_HEIGHT + Spacing.xs,
  );
  const [buttonHidden, setButtonHidden] = useState(false);
  const scrollState = useSharedValue({ anchor: 0, hidden: false });
  const contentHeight = useSharedValue(0);
  const viewportHeight = useSharedValue(0);
  const buttonProgress = useSharedValue(0);
  const listTop = insets.top + HEADER_HEIGHT;
  const insetList = Platform.OS === "ios";
  const onScroll = useAnimatedScrollHandler((event) => {
    const previous = scrollState.get();
    const inset = event.contentInset.top;
    const next = scrollVisibility(
      previous,
      event.contentOffset.y + inset,
      event.contentSize.height - event.layoutMeasurement.height + inset,
    );
    scrollState.set(next);
  });
  useAnimatedReaction(
    () =>
      contentHeight.get() + (insetList ? listTop : 0) - viewportHeight.get(),
    (maxOffset) => {
      if (maxOffset <= 0) scrollState.set({ anchor: 0, hidden: false });
    },
    [insetList, listTop],
  );
  useAnimatedReaction(
    () => scrollState.get().hidden,
    (hidden, previous) => {
      if (hidden === previous) return;
      scheduleOnRN(setButtonHidden, hidden);
      const target = hidden ? 1 : 0;
      buttonProgress.set(
        reducedMotion
          ? withTiming(target, {
              duration: 150,
              easing: Easing.bezier(0.23, 1, 0.32, 1),
              reduceMotion: ReduceMotion.Never,
            })
          : withSpring(target, {
              duration: 400,
              dampingRatio: 1,
              overshootClamping: true,
            }),
      );
    },
  );
  const buttonStyle = useAnimatedStyle(() => ({
    opacity: 1 - buttonProgress.get(),
    transform: [
      {
        translateY: reducedMotion
          ? 0
          : buttonProgress.get() * (buttonHeight + insets.bottom),
      },
    ],
  }));
  const busyRef = useRef(false);
  const modalAtRef = useRef(0);
  const fadeStop = (y: number) => `${Math.round((y / listTop) * 100)}%`;
  const headerFade = `linear-gradient(to bottom, ${Colors.background} ${fadeStop(insets.top)}, ${Colors.background}E6 ${fadeStop(insets.top + Spacing.sm + ControlSize.default / 2)}, ${Colors.background}00 100%)`;
  const listeningFade = `linear-gradient(to top, ${Colors.background} 50%, ${Colors.background}00 100%)`;

  const markModal = () => {
    modalAtRef.current = Date.now();
  };

  const runSessionAction = (
    session: TimelineSession,
    action: keyof SessionActions,
  ) => {
    if (Date.now() - modalAtRef.current < MODAL_SETTLE_MS) return;
    markModal();
    if (action === "delete") void handleDelete(session);
    else
      setSessionSheet({
        kind: action === "rename" ? "rename" : "folder",
        session,
      });
  };

  const handleDelete = async (session: TimelineSession) => {
    try {
      const confirmed = await confirmDestructive(
        `Delete "${session.title || "Untitled"}"?`,
        "Delete",
      );
      if (!confirmed) return;
      await deleteSession(session.id);
    } catch (error) {
      captureOperationalError(error, {
        operation: "session_delete",
        tags: { entry_point: "mobile_home" },
      });
    } finally {
      markModal();
    }
  };

  const createAndOpen = async (listen = false) => {
    const entryPoint = listen ? "start_listening" : "new_note";
    if (busyRef.current) return;
    busyRef.current = true;
    try {
      let listenParam: "1" | "local" | "stt" | undefined;
      if (listen) {
        const decision = await requestAiDataSharingConsent({
          accountId: auth.session?.user.id ?? null,
          kinds: ["stt", "llm"],
          entryPoint: "recording",
          hasPro: auth.billing.isPro,
          bypass: auth.bypass,
        });
        const nextParam = autoListenParamForDecision(decision);
        if (!nextParam) return;
        listenParam = nextParam;
      }
      const sessionId = await createSession({
        entryPoint,
        ownerUserId: auth.session?.user.id,
      });
      router.push({
        pathname: "/note/[id]",
        params: { id: sessionId, ...(listenParam && { listen: listenParam }) },
      });
    } catch (error) {
      captureOperationalError(error, {
        operation: "session_create",
        tags: {
          entry_point: entryPoint,
        },
      });
    } finally {
      busyRef.current = false;
    }
  };

  return (
    <SafeAreaView edges={["left", "right", "bottom"]} style={styles.safeArea}>
      <View style={styles.timeline}>
        <Animated.FlatList
          testID="note-list"
          data={items}
          keyExtractor={(item) => item.key}
          initialNumToRender={12}
          maxToRenderPerBatch={12}
          windowSize={7}
          onEndReached={loadMore}
          onEndReachedThreshold={0.5}
          style={styles.list}
          contentInset={insetList ? { top: listTop } : undefined}
          contentOffset={insetList ? { x: 0, y: -listTop } : undefined}
          scrollIndicatorInsets={{ top: listTop }}
          contentContainerStyle={[
            styles.listContent,
            {
              paddingTop: insetList ? 0 : listTop,
              paddingBottom: buttonHeight + Spacing.lg,
            },
          ]}
          keyboardShouldPersistTaps="handled"
          onContentSizeChange={(_width, height) => contentHeight.set(height)}
          onLayout={(event) =>
            viewportHeight.set(event.nativeEvent.layout.height)
          }
          onScroll={onScroll}
          scrollEventThrottle={16}
          refreshControl={
            <RefreshControl
              refreshing={refresh.isPending}
              onRefresh={() => {
                if (!refresh.isPending) refresh.mutate();
              }}
              tintColor={Colors.muted}
              colors={[Colors.muted]}
              progressBackgroundColor={Colors.background}
              progressViewOffset={listTop}
            />
          }
          ListHeaderComponent={
            showActionButtonCard ? (
              <ActionButtonCard
                onConfigure={() => router.push("/action-button")}
                onDismiss={() => void dismissActionButtonCard()}
              />
            ) : null
          }
          ListEmptyComponent={
            <View
              style={[styles.empty, insetList && { paddingBottom: listTop }]}
              testID="note-list-empty"
            >
              <Text style={styles.emptyTitle}>
                {isLoading
                  ? "Loading meetings…"
                  : error
                    ? "Couldn't load meetings"
                    : "No meetings yet"}
              </Text>
              {error ? (
                <Button label="Retry" onPress={retry} variant="outline" />
              ) : !isLoading ? (
                <Text style={styles.emptyBody}>
                  Start listening to take your first note.
                </Text>
              ) : null}
            </View>
          }
          ListFooterComponent={
            items.length === 0 ? null : error ? (
              <Button label="Retry" onPress={retry} variant="ghost" />
            ) : isLoading || hasMore ? (
              <Button
                label="Load more"
                onPress={loadMore}
                loading={isLoading}
                variant="ghost"
              />
            ) : null
          }
          renderItem={({ item, index }) => {
            if (item.type === "header") {
              return (
                <Text
                  accessibilityRole="header"
                  style={[
                    styles.sectionLabel,
                    index === 0 && styles.firstSectionLabel,
                  ]}
                >
                  {item.label}
                </Text>
              );
            }
            return (
              <SessionCard
                session={item.session}
                showFolder={sidebarPreferences.showFolder}
                showTags={sidebarPreferences.showTags}
                onPress={() => router.push(`/note/${item.session.id}`)}
                actions={{
                  rename: () => runSessionAction(item.session, "rename"),
                  moveToFolder: () =>
                    runSessionAction(item.session, "moveToFolder"),
                  delete: () => runSessionAction(item.session, "delete"),
                }}
              />
            );
          }}
        />

        <View style={[styles.header, { paddingTop: insets.top + Spacing.sm }]}>
          <View
            pointerEvents="none"
            style={[
              styles.headerFade,
              { experimental_backgroundImage: headerFade },
            ]}
          />
          <UserAvatarButton
            accessibilityLabel="Open settings"
            onPress={() => {
              if (navigation.isFocused()) router.push("/settings");
            }}
            testID="open-settings"
            user={auth.session?.user ?? null}
          />
          <View style={styles.headerActions}>
            <IconButton
              accessibilityLabel="Create new note"
              icon="new-note"
              onPress={() => void createAndOpen()}
              testID="new-note"
              tone="muted"
            />
            <IconButton
              accessibilityLabel="Search meetings"
              icon="search"
              onPress={() => setSearching(true)}
              testID="search-notes"
              tone="muted"
            />
          </View>
        </View>

        <Animated.View
          style={[styles.listeningButton, buttonStyle]}
          onLayout={(event) => setButtonHeight(event.nativeEvent.layout.height)}
          pointerEvents={buttonHidden ? "none" : "box-none"}
          accessibilityElementsHidden={buttonHidden}
          importantForAccessibility={
            buttonHidden ? "no-hide-descendants" : "auto"
          }
        >
          <View
            pointerEvents="none"
            style={[
              styles.listeningFade,
              { experimental_backgroundImage: listeningFade },
            ]}
          />
          <StartListeningButton onPress={() => void createAndOpen(true)} />
        </Animated.View>
      </View>
      <SessionActionSheets
        sheet={sessionSheet}
        onClose={(kind) => {
          markModal();
          setSessionSheet((current) =>
            current?.kind === kind ? null : current,
          );
        }}
      />
      {searching && (
        <SearchPalette
          onClose={() => setSearching(false)}
          onOpenSession={(session) => {
            setSearching(false);
            router.push(`/note/${session.id}`);
          }}
          onOpenSettings={() => {
            setSearching(false);
            router.push("/settings");
          }}
          onSessionAction={(session, action) => {
            setSearching(false);
            requestAnimationFrame(() => {
              runSessionAction(session, action);
            });
          }}
        />
      )}
    </SafeAreaView>
  );
}

const useStyles = createStyleHook((Colors) => ({
  safeArea: {
    flex: 1,
    backgroundColor: Colors.background,
  },
  header: {
    position: "absolute",
    top: 0,
    left: 0,
    right: 0,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: Spacing.md,
    paddingBottom: Spacing.md,
  },
  headerFade: {
    position: "absolute",
    top: 0,
    left: 0,
    right: 0,
    bottom: 0,
  },
  headerActions: {
    flexDirection: "row",
    gap: Spacing.xs,
  },
  list: {
    flex: 1,
  },
  timeline: {
    flex: 1,
  },
  listeningButton: {
    position: "absolute",
    left: 0,
    right: 0,
    bottom: 0,
  },
  listeningFade: {
    position: "absolute",
    top: -Spacing.lg,
    left: 0,
    right: 0,
    bottom: 0,
  },
  listContent: {
    flexGrow: 1,
    paddingHorizontal: Spacing.md,
  },
  empty: {
    flexGrow: 1,
    alignItems: "center",
    justifyContent: "center",
    paddingHorizontal: Spacing.md,
    gap: Spacing.sm,
  },
  emptyTitle: {
    ...Typography.section,
    ...headingFont,
    textAlign: "center",
    color: Colors.ink,
  },
  emptyBody: {
    ...Typography.body,
    textAlign: "center",
    color: Colors.muted,
  },
  sectionLabel: {
    ...Typography.caption,
    ...headingFont,
    color: Colors.muted,
    paddingHorizontal: Spacing.compact,
    marginTop: Spacing.lg,
    marginBottom: Spacing.xs,
  },
  firstSectionLabel: {
    marginTop: Spacing.xs,
  },
}));
