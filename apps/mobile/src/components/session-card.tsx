import MenuView, {
  type MenuAction,
  type MenuComponentRef,
} from "@expo/ui/community/menu";
import { Ionicons } from "@expo/vector-icons";
import { useRef, useState } from "react";
import {
  Platform,
  Pressable,
  StyleSheet,
  Text,
  useWindowDimensions,
  View,
} from "react-native";
import { Gesture, GestureDetector } from "react-native-gesture-handler";
import Animated, {
  useAnimatedStyle,
  useSharedValue,
  withTiming,
  type SharedValue,
} from "react-native-reanimated";
import { scheduleOnRN } from "react-native-worklets";

import { fullSwipeAction } from "@/components/full-swipe";
import {
  ControlSize,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { relativeLabel, type TimelineSession } from "@/data/timeline";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export type SessionActions = {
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

const SWIPE_TAP_GUARD_MS = 300;
const ICON_SIZE = 16;
const LARGE_TEXT_SCALE = 1.3;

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
  const { fontScale } = useWindowDimensions();
  const [width, setWidth] = useState<number>();
  const menuRef = useRef<MenuComponentRef>(null);
  const translateX = useSharedValue(0);
  const swiping = useSharedValue(false);
  const swipeRef = useRef({ active: false, endedAt: 0 });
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
      onPress={() => {
        const swipe = swipeRef.current;
        if (swipe.active || Date.now() - swipe.endedAt < SWIPE_TAP_GUARD_MS)
          return;
        onPress();
      }}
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
      <View style={styles.titleRow}>
        <Ionicons
          name={session.hasEvent ? "calendar-outline" : "document-text-outline"}
          size={ICON_SIZE}
          color={Colors.muted}
          style={{
            marginTop: (Typography.body.lineHeight * fontScale - ICON_SIZE) / 2,
          }}
        />
        <Text
          style={styles.title}
          numberOfLines={fontScale > LARGE_TEXT_SCALE ? 2 : 1}
        >
          {title}
        </Text>
      </View>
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

  const startSwipe = () => {
    swipeRef.current.active = true;
  };
  const finishSwipe = () => {
    swipeRef.current = { active: false, endedAt: Date.now() };
  };
  const completeSwipe = (travel: number) => {
    const action = fullSwipeAction(travel, width ?? 0);
    if (action) actions?.[action]();
  };
  const pan = Gesture.Pan()
    .enabled(width != null)
    .activeOffsetX([-10, 10])
    .failOffsetY([-10, 10])
    .onStart(() => {
      swiping.set(true);
      scheduleOnRN(startSwipe);
    })
    .onUpdate((event) => {
      const limit = width ?? 0;
      translateX.set(Math.max(-limit, Math.min(limit, event.translationX)));
    })
    .onEnd((event, success) => {
      if (success) scheduleOnRN(completeSwipe, event.translationX);
    })
    .onFinalize(() => {
      translateX.set(withTiming(0, { duration: 200 }));
      if (!swiping.get()) return;
      swiping.set(false);
      scheduleOnRN(finishSwipe);
    });
  const rowStyle = useAnimatedStyle(() => ({
    transform: [{ translateX: translateX.get() }],
  }));

  if (!actions) return row;

  return (
    <GestureDetector gesture={pan}>
      <View style={styles.swipeContainer}>
        <SwipeAction
          side="left"
          translation={translateX}
          icon="folder-outline"
          label="Move"
        />
        <SwipeAction
          side="right"
          translation={translateX}
          icon="trash-outline"
          label="Delete"
        />
        <Animated.View style={rowStyle}>{row}</Animated.View>
      </View>
    </GestureDetector>
  );
}

function SwipeAction({
  side,
  translation,
  icon,
  label,
}: {
  side: "left" | "right";
  translation: SharedValue<number>;
  icon: "folder-outline" | "trash-outline";
  label: string;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const destructive = side === "right";
  const fill = useAnimatedStyle(() => {
    const travel = side === "left" ? translation.get() : -translation.get();
    return {
      opacity: travel > 0 ? 1 : 0,
      width: Math.max(0, travel - Spacing.sm),
    };
  });
  const foreground = destructive
    ? Colors.destructiveForeground
    : Colors.primaryForeground;
  return (
    <View
      importantForAccessibility="no-hide-descendants"
      accessibilityElementsHidden
      style={[
        styles.swipeTrack,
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
  swipeContainer: {
    overflow: "hidden",
  },
  swipeTrack: {
    ...StyleSheet.absoluteFill,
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
  titleRow: {
    flexDirection: "row",
    gap: Spacing.sm,
  },
  title: {
    flex: 1,
    ...Typography.body,
    color: Colors.ink,
  },
  folderRow: {
    marginLeft: ICON_SIZE + Spacing.sm,
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.xs,
  },
  folder: {
    flex: 1,
    ...Typography.caption,
    color: Colors.muted,
  },
  time: {
    marginLeft: ICON_SIZE + Spacing.sm,
    ...Typography.meta,
    color: Colors.muted,
  },
  tags: {
    marginLeft: ICON_SIZE + Spacing.sm,
    ...Typography.caption,
    color: Colors.muted,
  },
}));
