import { GlassView } from "expo-glass-effect";
import { useRef, useState } from "react";
import {
  FlatList,
  Keyboard,
  KeyboardAvoidingView,
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { useAuth } from "@/auth/context";
import {
  SessionActionSheets,
  type SessionSheet,
} from "@/components/session-action-sheets";
import { SessionCard } from "@/components/session-card";
import { useGlass } from "@/components/ui/glass";
import { IconButton } from "@/components/ui/icon-button";
import { NativeIcon } from "@/components/ui/native-icon";
import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { useSearchSuggestions } from "@/data/recent-sessions";
import { useSessionSearch } from "@/data/search";
import { useSidebarItemPreferences } from "@/data/sidebar-preferences";
import type { TimelineSession } from "@/data/timeline";
import { captureAnalytics } from "@/lib/analytics";
import { useMountEffect } from "@/lib/use-mount-effect";
import {
  createStyleHook,
  useAppColorScheme,
  useColors,
} from "@/settings/theme-provider";

type PaletteRow =
  | { key: string; type: "heading"; label: string; separator: boolean }
  | { key: string; type: "session"; session: TimelineSession }
  | { key: string; type: "page"; label: string };

function SearchAnalytics({ resultCount }: { resultCount: number }) {
  useMountEffect(() => {
    captureAnalytics("search_performed", {
      entry_point: "mobile_home",
      result_count: resultCount,
      entity_types: ["note"],
    });
  });
  return null;
}

export function SearchPalette({
  onClose,
  onOpenSession,
  onOpenSettings,
  onDeleteSession,
}: {
  onClose: () => void;
  onOpenSession: (session: TimelineSession) => void;
  onOpenSettings: () => void;
  onDeleteSession: (session: TimelineSession) => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const colorScheme = useAppColorScheme();
  const insets = useSafeAreaInsets();
  const sidebarPreferences = useSidebarItemPreferences();
  const [query, setQuery] = useState("");
  const [settledQuery, setSettledQuery] = useState("");
  const [sessionSheet, setSessionSheet] = useState<SessionSheet>(null);
  const isSettled = settledQuery === query.trim();
  const auth = useAuth();
  const accountUserId = auth.session?.user.id ?? null;
  const search = useSessionSearch(isSettled ? settledQuery : "", accountUserId);
  const suggestions = useSearchSuggestions(accountUserId);
  const inputRef = useRef<TextInput>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hasQuery = query.trim() !== "";
  const hasGlass = useGlass();
  const recent = suggestions.data?.recent ?? [];
  const notes = suggestions.data?.notes ?? [];
  const sessionRows = (sessions: TimelineSession[], prefix: string) =>
    sessions.map(
      (session): PaletteRow => ({
        key: `${prefix}${session.id}`,
        type: "session",
        session,
      }),
    );
  const heading = (label: string, separator: boolean): PaletteRow => ({
    key: `heading-${label}`,
    type: "heading",
    label,
    separator,
  });
  const rows: PaletteRow[] = hasQuery
    ? sessionRows(search.results, "")
    : suggestions.isLoading
      ? []
      : [
          ...(recent.length > 0
            ? [heading("Recent", false), ...sessionRows(recent, "recent-")]
            : []),
          heading("Go to", recent.length > 0),
          { key: "page-settings", type: "page", label: "Settings" },
          ...(notes.length > 0
            ? [heading("All Notes", true), ...sessionRows(notes, "")]
            : []),
        ];
  const hasMore = hasQuery
    ? search.hasMore
    : Boolean(suggestions.data?.hasMore);

  useMountEffect(() => () => {
    if (timerRef.current) clearTimeout(timerRef.current);
  });

  const handleSearchChange = (value: string) => {
    setQuery(value);
    if (timerRef.current) clearTimeout(timerRef.current);
    const term = value.trim();
    if (!term) {
      timerRef.current = null;
      setSettledQuery("");
      return;
    }
    timerRef.current = setTimeout(() => {
      timerRef.current = null;
      setSettledQuery(term);
    }, 300);
  };

  return (
    <Modal
      transparent
      visible
      onRequestClose={onClose}
      onShow={() => inputRef.current?.focus()}
      statusBarTranslucent
      navigationBarTranslucent
    >
      <GestureHandlerRootView style={styles.root}>
        <Pressable
          accessible={false}
          onPress={onClose}
          style={styles.backdrop}
        />
        <KeyboardAvoidingView
          behavior={Platform.OS === "ios" ? "padding" : "height"}
          pointerEvents="box-none"
          style={styles.keyboard}
        >
          <View
            pointerEvents="box-none"
            style={[
              styles.overlay,
              {
                paddingTop: insets.top + Spacing.md,
                paddingBottom: insets.bottom + Spacing.md,
              },
            ]}
          >
            <View
              accessibilityViewIsModal
              onAccessibilityEscape={onClose}
              style={[styles.palette, !hasGlass && styles.fallback]}
            >
              {hasGlass && (
                <GlassView
                  colorScheme={colorScheme}
                  glassEffectStyle="regular"
                  pointerEvents="none"
                  style={StyleSheet.absoluteFill}
                />
              )}
              <View style={styles.searchBar}>
                <NativeIcon name="search" size={16} color={Colors.muted} />
                <TextInput
                  ref={inputRef}
                  accessibilityLabel="Search meetings"
                  autoCapitalize="none"
                  autoCorrect={false}
                  onChangeText={handleSearchChange}
                  placeholder="Search meetings"
                  placeholderTextColor={Colors.muted}
                  returnKeyType="search"
                  style={styles.input}
                  value={query}
                />
                {query !== "" && (
                  <IconButton
                    accessibilityLabel="Clear search"
                    icon="close"
                    iconSize={16}
                    onPress={() => {
                      handleSearchChange("");
                      inputRef.current?.focus();
                    }}
                    tone="muted"
                  />
                )}
              </View>
              {settledQuery !== "" &&
                settledQuery === query.trim() &&
                !search.error &&
                !search.isLoading && (
                  <SearchAnalytics
                    key={settledQuery}
                    resultCount={search.results.length}
                  />
                )}
              <FlatList
                data={rows}
                keyExtractor={(row) => row.key}
                keyboardShouldPersistTaps="handled"
                keyboardDismissMode="on-drag"
                style={styles.results}
                contentContainerStyle={styles.resultContent}
                ListFooterComponent={
                  hasMore ? (
                    <Text style={styles.empty}>
                      {hasQuery
                        ? "Showing the first 50 matches. Narrow your search to find more."
                        : "Search to find older notes."}
                    </Text>
                  ) : null
                }
                ListEmptyComponent={
                  hasQuery ? (
                    <Text style={styles.empty} accessibilityLiveRegion="polite">
                      {!isSettled || search.isLoading
                        ? "Searching…"
                        : search.error
                          ? "Couldn't search"
                          : "No matches"}
                    </Text>
                  ) : null
                }
                renderItem={({ item }) => {
                  if (item.type === "heading") {
                    return (
                      <Text
                        accessibilityRole="header"
                        style={[
                          styles.heading,
                          item.separator && styles.separator,
                        ]}
                      >
                        {item.label}
                      </Text>
                    );
                  }
                  if (item.type === "page") {
                    return (
                      <Pressable
                        accessibilityLabel={item.label}
                        accessibilityRole="button"
                        onPress={onOpenSettings}
                        style={({ pressed }) => [
                          styles.page,
                          pressed && styles.pagePressed,
                        ]}
                      >
                        <NativeIcon
                          name="settings"
                          size={16}
                          color={Colors.muted}
                        />
                        <Text style={styles.pageLabel} numberOfLines={1}>
                          {item.label}
                        </Text>
                      </Pressable>
                    );
                  }
                  return (
                    <SessionCard
                      session={item.session}
                      showFolder={sidebarPreferences.showFolder}
                      showTags={sidebarPreferences.showTags}
                      onPress={() => {
                        if (hasQuery) {
                          captureAnalytics("search_result_opened", {
                            entry_point: "mobile_home",
                            result_type: "session",
                          });
                        }
                        onOpenSession(item.session);
                      }}
                      actions={{
                        rename: () => {
                          Keyboard.dismiss();
                          setSessionSheet({
                            kind: "rename",
                            session: item.session,
                          });
                        },
                        moveToFolder: () => {
                          Keyboard.dismiss();
                          setSessionSheet({
                            kind: "folder",
                            session: item.session,
                          });
                        },
                        delete: () => onDeleteSession(item.session),
                      }}
                      plain
                    />
                  );
                }}
              />
            </View>
          </View>
        </KeyboardAvoidingView>
        <SessionActionSheets
          sheet={sessionSheet}
          onClose={(kind) =>
            setSessionSheet((current) =>
              current?.kind === kind ? null : current,
            )
          }
        />
      </GestureHandlerRootView>
    </Modal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  backdrop: {
    ...StyleSheet.absoluteFill,
    backgroundColor: Colors.scrim,
  },
  overlay: {
    flex: 1,
    paddingHorizontal: Spacing.md,
  },
  root: {
    flex: 1,
  },
  keyboard: {
    flex: 1,
  },
  palette: {
    width: "100%",
    maxWidth: 560,
    maxHeight: "100%",
    alignSelf: "center",
    flexShrink: 1,
    borderRadius: Radius.panel,
    borderCurve: CornerCurve.squircle,
    overflow: "hidden",
  },
  fallback: {
    backgroundColor: Colors.surface,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.border,
  },
  searchBar: {
    flexDirection: "row",
    alignItems: "center",
    paddingLeft: Spacing.md,
    paddingRight: Spacing.sm,
    paddingVertical: Spacing.sm,
    gap: Spacing.xs,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: Colors.border,
  },
  input: {
    flex: 1,
    minHeight: 44,
    paddingHorizontal: Spacing.sm,
    transform: [{ translateY: -2 }],
    ...Typography.body,
    color: Colors.ink,
  },
  results: {
    flexGrow: 0,
    flexShrink: 1,
    maxHeight: 440,
  },
  resultContent: {
    padding: Spacing.sm,
  },
  heading: {
    paddingHorizontal: Spacing.compact,
    paddingVertical: Spacing.xs,
    ...Typography.groupLabel,
    color: Colors.muted,
  },
  separator: {
    marginTop: Spacing.sm,
    paddingTop: Spacing.md,
    borderTopWidth: StyleSheet.hairlineWidth,
    borderTopColor: Colors.border,
  },
  page: {
    minHeight: ControlSize.row,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
    paddingHorizontal: Spacing.compact,
    paddingVertical: Spacing.sm,
    borderRadius: Radius.row,
    borderCurve: CornerCurve.squircle,
  },
  pagePressed: {
    backgroundColor: Colors.accentSurface,
  },
  pageLabel: {
    flex: 1,
    ...Typography.body,
    color: Colors.ink,
  },
  empty: {
    padding: Spacing.md,
    ...Typography.body,
    color: Colors.muted,
    textAlign: "center",
  },
}));
