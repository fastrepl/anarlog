import { useRef, useState } from "react";
import {
  FlatList,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";

import { useAuth } from "@/auth/context";
import { SessionCard, type SessionActions } from "@/components/session-card";
import { Button } from "@/components/ui/button";
import { IconButton } from "@/components/ui/icon-button";
import { NativeIcon } from "@/components/ui/native-icon";
import { PanelModal } from "@/components/ui/panel-modal";
import {
  ControlSize,
  CornerCurve,
  MonoFont,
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
import { createStyleHook, useColors } from "@/settings/theme-provider";

const CANCEL_MAX_SCALE = 1.3;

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
  onSessionAction,
}: {
  onClose: () => void;
  onOpenSession: (session: TimelineSession) => void;
  onOpenSettings: () => void;
  onSessionAction: (
    session: TimelineSession,
    action: keyof SessionActions,
  ) => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const sidebarPreferences = useSidebarItemPreferences();
  const [query, setQuery] = useState("");
  const [settledQuery, setSettledQuery] = useState("");
  const isSettled = settledQuery === query.trim();
  const auth = useAuth();
  const accountUserId = auth.session?.user.id ?? null;
  const search = useSessionSearch(isSettled ? settledQuery : "", accountUserId);
  const suggestions = useSearchSuggestions(accountUserId);
  const inputRef = useRef<TextInput>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hasQuery = query.trim() !== "";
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
    <PanelModal
      header={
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
          <Button
            label="Cancel"
            maxFontSizeMultiplier={CANCEL_MAX_SCALE}
            onPress={onClose}
            style={styles.cancel}
            variant="ghost"
          />
        </View>
      }
      onClose={onClose}
      onShow={() => inputRef.current?.focus()}
      placement="top"
    >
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
                accessibilityLabel={item.label}
                accessibilityRole="header"
                style={[styles.heading, item.separator && styles.separator]}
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
                <NativeIcon name="settings" size={16} color={Colors.muted} />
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
                rename: () => onSessionAction(item.session, "rename"),
                moveToFolder: () =>
                  onSessionAction(item.session, "moveToFolder"),
                delete: () => onSessionAction(item.session, "delete"),
              }}
              plain
            />
          );
        }}
      />
    </PanelModal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  searchBar: {
    flexDirection: "row",
    alignItems: "center",
    paddingLeft: Spacing.sm + Spacing.compact,
    paddingRight: Spacing.xs,
    paddingVertical: Spacing.xs,
    gap: Spacing.sm,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: Colors.border,
  },
  input: {
    flex: 1,
    minWidth: 0,
    minHeight: 44,
    padding: 0,
    ...Typography.body,
    lineHeight: undefined,
    color: Colors.ink,
  },
  cancel: {
    paddingHorizontal: Spacing.sm,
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
    ...Typography.caption,
    fontFamily: MonoFont,
    fontWeight: "500",
    letterSpacing: 0.6,
    textTransform: "uppercase",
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
