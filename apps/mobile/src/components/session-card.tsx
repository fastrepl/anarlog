import MenuView, {
  type MenuAction,
  type MenuComponentRef,
} from "@expo/ui/community/menu";
import { Ionicons } from "@expo/vector-icons";
import { useRef, useState } from "react";
import { Platform, Pressable, Text, View } from "react-native";
import ReanimatedSwipeable, {
  SwipeDirection,
  type SwipeableMethods,
} from "react-native-gesture-handler/ReanimatedSwipeable";
import Animated, {
  useAnimatedStyle,
  type SharedValue,
} from "react-native-reanimated";

import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { relativeLabel, type TimelineSession } from "@/data/timeline";
import { createStyleHook, useColors } from "@/settings/theme-provider";

type SessionActions = {
  rename: () => void;
  moveToFolder: () => void;
  delete: () => void;
};

const MENU_ACTIONS: MenuAction[] = [
  { id: "rename", title: "Rename", image: "pencil" },
  { id: "moveToFolder", title: "Move to folder", image: "folder" },
  {
    id: "delete",
    title: "Delete",
    image: "trash",
    attributes: { destructive: true },
  },
];

const ACCESSIBILITY_ACTIONS = MENU_ACTIONS.map(({ id, title }) => ({
  name: id as keyof SessionActions,
  label: title,
}));

const FULL_SWIPE_RATIO = 0.6;

export function SessionCard({
  session,
  showFolder,
  showTags,
  onPress,
  actions,
  plain = false,
}: {
  session: TimelineSession;
  showFolder: boolean;
  showTags: boolean;
  onPress: () => void;
  actions?: SessionActions;
  plain?: boolean;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const [width, setWidth] = useState<number>();
  const swipeableRef = useRef<SwipeableMethods>(null);
  const menuRef = useRef<MenuComponentRef>(null);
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
      accessibilityActions={actions && ACCESSIBILITY_ACTIONS}
      accessibilityHint={
        actions
          ? "Long press for actions. Swipe left to delete or right to move."
          : undefined
      }
      accessibilityLabel={accessibilityLabel}
      accessibilityRole="button"
      onAccessibilityAction={({ nativeEvent }) => {
        const action =
          actions?.[nativeEvent.actionName as keyof SessionActions];
        action?.();
      }}
      onLongPress={
        actions
          ? () => {
              if (Platform.OS === "android") menuRef.current?.show();
            }
          : undefined
      }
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
        setWidth((current) => (current === nextWidth ? current : nextWidth));
      }}
      style={styles.row}
    >
      {actions && width != null ? (
        <MenuView
          key={width}
          ref={menuRef}
          actions={MENU_ACTIONS}
          onPressAction={({ nativeEvent }) => {
            actions[nativeEvent.event as keyof SessionActions]?.();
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

  if (!actions) return row;

  return (
    <ReanimatedSwipeable
      ref={swipeableRef}
      friction={1}
      overshootLeft={false}
      overshootRight={false}
      leftThreshold={width != null ? width * FULL_SWIPE_RATIO : undefined}
      rightThreshold={width != null ? width * FULL_SWIPE_RATIO : undefined}
      onSwipeableWillOpen={(direction) => {
        swipeableRef.current?.close();
        if (direction === SwipeDirection.LEFT) actions.delete();
        else actions.moveToFolder();
      }}
      renderLeftActions={(_progress, translation) =>
        width != null && (
          <SwipeAction
            side="left"
            width={width}
            translation={translation}
            icon="folder-outline"
            label="Move"
          />
        )
      }
      renderRightActions={(_progress, translation) =>
        width != null && (
          <SwipeAction
            side="right"
            width={width}
            translation={translation}
            icon="trash-outline"
            label="Delete"
          />
        )
      }
    >
      {row}
    </ReanimatedSwipeable>
  );
}

function SwipeAction({
  side,
  width,
  translation,
  icon,
  label,
}: {
  side: "left" | "right";
  width: number;
  translation: SharedValue<number>;
  icon: "folder-outline" | "trash-outline";
  label: string;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const destructive = side === "right";
  const fill = useAnimatedStyle(() => ({
    width: Math.max(
      0,
      (side === "left" ? translation.value : -translation.value) - Spacing.sm,
    ),
  }));
  const foreground = destructive
    ? Colors.destructiveForeground
    : Colors.primaryForeground;
  return (
    <View
      importantForAccessibility="no-hide-descendants"
      accessibilityElementsHidden
      style={[
        styles.swipeTrack,
        { width },
        side === "left" ? styles.swipeTrackLeft : styles.swipeTrackRight,
      ]}
    >
      <Animated.View
        style={[
          styles.swipeAction,
          destructive ? styles.swipeActionDelete : styles.swipeActionMove,
          side === "left" ? styles.swipeActionLeft : styles.swipeActionRight,
          fill,
        ]}
      >
        <Ionicons name={icon} size={20} color={foreground} />
        <Text
          numberOfLines={1}
          style={[styles.swipeActionLabel, { color: foreground }]}
        >
          {label}
        </Text>
      </Animated.View>
    </View>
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
  swipeTrack: {
    flexDirection: "row",
  },
  swipeTrackLeft: {
    justifyContent: "flex-start",
  },
  swipeTrackRight: {
    justifyContent: "flex-end",
  },
  swipeAction: {
    alignItems: "center",
    flexDirection: "row",
    gap: Spacing.xs,
    overflow: "hidden",
    paddingHorizontal: Spacing.compact,
    borderRadius: Radius.row,
    borderCurve: CornerCurve.squircle,
  },
  swipeActionLeft: {
    justifyContent: "flex-start",
  },
  swipeActionRight: {
    justifyContent: "flex-end",
  },
  swipeActionDelete: {
    backgroundColor: Colors.destructive,
  },
  swipeActionMove: {
    backgroundColor: Colors.primary,
  },
  swipeActionLabel: {
    ...Typography.caption,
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
