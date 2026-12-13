import MenuView, { type MenuAction } from "@expo/ui/community/menu";
import { Ionicons } from "@expo/vector-icons";
import { useRef, useState } from "react";
import { Pressable, Text, View } from "react-native";
import ReanimatedSwipeable, {
  type SwipeableMethods,
} from "react-native-gesture-handler/ReanimatedSwipeable";

import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { relativeLabel, type TimelineSession } from "@/data/timeline";
import { createStyleHook, useColors } from "@/settings/theme-provider";

const DELETE_ACTIONS: MenuAction[] = [
  {
    id: "delete",
    title: "Delete",
    image: "trash",
    attributes: { destructive: true },
  },
];

const SWIPE_ACTION_WIDTH = 88;

export function SessionCard({
  session,
  showFolder,
  showTags,
  onPress,
  onDelete,
  plain = false,
}: {
  session: TimelineSession;
  showFolder: boolean;
  showTags: boolean;
  onPress: () => void;
  onDelete?: () => void;
  plain?: boolean;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const [width, setWidth] = useState<number>();
  const swipeableRef = useRef<SwipeableMethods>(null);
  const title = session.title || "Untitled";
  const folder = showFolder ? session.folderPath : "";
  const tags = showTags ? session.tags.map((tag) => `#${tag}`).join(" ") : "";
  const accessibilityLabel = [
    title,
    folder ? `Folder ${folder}` : "",
    relativeLabel(session.startedAt),
    tags,
  ]
    .filter(Boolean)
    .join(", ");

  const content = (
    <Pressable
      accessibilityHint={
        onDelete ? "Long press or swipe left for actions" : undefined
      }
      accessibilityLabel={accessibilityLabel}
      accessibilityRole="button"
      onPress={onPress}
      testID="note-card"
      style={({ pressed }) => [
        styles.card,
        !plain && styles.onCanvas,
        { width },
        pressed && styles.cardPressed,
      ]}
    >
      {folder && (
        <View style={styles.folderRow}>
          <Ionicons name="folder-outline" size={12} color={Colors.muted} />
          <Text style={styles.folder} numberOfLines={1}>
            {folder}
          </Text>
        </View>
      )}
      <Text
        style={[styles.title, !session.title && styles.titleEmpty]}
        numberOfLines={1}
      >
        {title}
      </Text>
      <Text style={styles.time}>{relativeLabel(session.startedAt)}</Text>
      {tags && (
        <Text style={styles.tags} numberOfLines={1}>
          {tags}
        </Text>
      )}
    </Pressable>
  );

  const row = (
    <View
      onLayout={({ nativeEvent }) => {
        const nextWidth = nativeEvent.layout.width;
        // Native MenuView measures its trigger on mount, so wait for this width.
        setWidth((current) => (current === nextWidth ? current : nextWidth));
      }}
      style={styles.row}
    >
      {onDelete && width != null ? (
        <MenuView
          key={width}
          actions={DELETE_ACTIONS}
          onPressAction={({ nativeEvent }) => {
            if (nativeEvent.event === "delete") onDelete();
          }}
          shouldOpenOnLongPress
        >
          {content}
        </MenuView>
      ) : (
        content
      )}
    </View>
  );

  if (!onDelete) return row;

  return (
    <ReanimatedSwipeable
      ref={swipeableRef}
      friction={2}
      overshootRight={false}
      rightThreshold={SWIPE_ACTION_WIDTH / 2}
      renderRightActions={() => (
        <Pressable
          accessibilityLabel={`Delete ${title}`}
          accessibilityRole="button"
          onPress={() => {
            swipeableRef.current?.close();
            onDelete();
          }}
          style={({ pressed }) => [
            styles.swipeAction,
            pressed && styles.swipeActionPressed,
          ]}
        >
          <Ionicons
            name="trash-outline"
            size={20}
            color={Colors.destructiveForeground}
          />
          <Text style={styles.swipeActionLabel}>Delete</Text>
        </Pressable>
      )}
    >
      {row}
    </ReanimatedSwipeable>
  );
}

const useStyles = createStyleHook((Colors) => ({
  row: {
    alignSelf: "stretch",
  },
  card: {
    minHeight: ControlSize.row,
    justifyContent: "center",
    gap: Spacing.xxs,
    paddingHorizontal: Spacing.compact,
    paddingVertical: Spacing.sm,
    borderRadius: Radius.row,
    borderCurve: CornerCurve.squircle,
    overflow: "hidden",
  },
  onCanvas: {
    backgroundColor: Colors.background,
  },
  cardPressed: {
    backgroundColor: Colors.accentSurface,
  },
  swipeAction: {
    width: SWIPE_ACTION_WIDTH,
    marginLeft: Spacing.sm,
    alignItems: "center",
    justifyContent: "center",
    gap: Spacing.xs,
    borderRadius: Radius.row,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.destructive,
  },
  swipeActionPressed: {
    opacity: 0.9,
  },
  swipeActionLabel: {
    ...Typography.caption,
    color: Colors.destructiveForeground,
  },
  title: {
    ...Typography.body,
    color: Colors.ink,
  },
  folderRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.xs,
  },
  folder: {
    flex: 1,
    ...Typography.caption,
    color: Colors.muted,
  },
  titleEmpty: {
    color: Colors.muted,
  },
  time: {
    ...Typography.meta,
    color: Colors.muted,
  },
  tags: {
    ...Typography.caption,
    color: Colors.muted,
  },
}));
