import { useRef, type ReactNode } from "react";
import {
  KeyboardAvoidingView,
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  useWindowDimensions,
  View,
} from "react-native";
import {
  Gesture,
  GestureDetector,
  GestureHandlerRootView,
} from "react-native-gesture-handler";
import Animated, {
  useAnimatedStyle,
  useSharedValue,
  withTiming,
} from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { scheduleOnRN } from "react-native-worklets";

import { CornerCurve, Radius, Spacing } from "@/constants/theme";
import { useKeyboardVisible } from "@/lib/use-keyboard-visible";
import { createStyleHook } from "@/settings/theme-provider";

const DISMISS_TRAVEL = 80;
const DISMISS_VELOCITY = 800;
const BLOCKED_RESISTANCE = 8;
const SETTLE = { duration: 200 };

export function PanelModal({
  children,
  header,
  onClose,
  onShow,
  placement,
  swipeToClose = true,
}: {
  children: ReactNode;
  header: ReactNode;
  onClose: () => void;
  onShow?: () => void;
  placement: "top" | "bottom";
  swipeToClose?: boolean;
}) {
  const styles = useStyles();
  const insets = useSafeAreaInsets();
  const { height } = useWindowDimensions();
  const keyboardVisible = useKeyboardVisible();
  const translateY = useSharedValue(0);
  const atBottom = placement === "bottom";
  const swipeToCloseRef = useRef(swipeToClose);
  swipeToCloseRef.current = swipeToClose;

  const finishSwipe = () => {
    if (swipeToCloseRef.current) onClose();
    else translateY.set(withTiming(0, SETTLE));
  };

  const pan = Gesture.Pan()
    .activeOffsetY(10)
    .failOffsetX([-20, 20])
    .onUpdate((event) => {
      const travel = Math.max(0, event.translationY);
      translateY.set(swipeToClose ? travel : travel / BLOCKED_RESISTANCE);
    })
    .onEnd((event, success) => {
      const dismissed =
        success &&
        swipeToClose &&
        (event.translationY > DISMISS_TRAVEL ||
          event.velocityY > DISMISS_VELOCITY);
      translateY.set(
        withTiming(dismissed ? height : 0, SETTLE, (finished) => {
          if (dismissed && finished) scheduleOnRN(finishSwipe);
        }),
      );
    });
  const panelStyle = useAnimatedStyle(() => ({
    transform: [{ translateY: translateY.get() }],
  }));
  const scrimStyle = useAnimatedStyle(() => ({
    opacity: 1 - translateY.get() / height,
  }));

  return (
    <Modal
      animationType={atBottom ? "slide" : "none"}
      navigationBarTranslucent
      onRequestClose={onClose}
      onShow={onShow}
      statusBarTranslucent
      transparent
      visible
    >
      <GestureHandlerRootView style={styles.root}>
        <Animated.View style={[styles.scrim, scrimStyle]}>
          <Pressable accessible={false} onPress={onClose} style={styles.root} />
        </Animated.View>
        <KeyboardAvoidingView
          behavior={Platform.OS === "ios" ? "padding" : "height"}
          pointerEvents="box-none"
          style={styles.root}
        >
          <View
            pointerEvents="box-none"
            style={[
              styles.overlay,
              atBottom && styles.overlayBottom,
              {
                paddingTop: insets.top + Spacing.sm,
                paddingBottom: keyboardVisible
                  ? Spacing.sm
                  : Math.max(insets.bottom, Spacing.sm),
              },
            ]}
          >
            <Animated.View
              accessibilityViewIsModal
              onAccessibilityEscape={onClose}
              style={[styles.panel, panelStyle]}
            >
              <GestureDetector gesture={pan}>
                <View>
                  <View style={styles.handle} />
                  {header}
                </View>
              </GestureDetector>
              <View style={styles.content}>{children}</View>
            </Animated.View>
          </View>
        </KeyboardAvoidingView>
      </GestureHandlerRootView>
    </Modal>
  );
}

const useStyles = createStyleHook((Colors) => ({
  root: { flex: 1 },
  scrim: {
    ...StyleSheet.absoluteFill,
    backgroundColor: Colors.scrim,
  },
  overlay: {
    flex: 1,
    paddingHorizontal: Spacing.sm,
  },
  overlayBottom: { justifyContent: "flex-end" },
  panel: {
    width: "100%",
    maxWidth: 560,
    alignSelf: "center",
    flexShrink: 1,
    overflow: "hidden",
    borderWidth: 1,
    borderColor: Colors.border,
    borderRadius: Radius.panel,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.popover,
  },
  handle: {
    width: 36,
    height: 4,
    marginTop: Spacing.sm,
    alignSelf: "center",
    borderRadius: Radius.pill,
    backgroundColor: Colors.border,
  },
  content: { flexShrink: 1 },
}));
