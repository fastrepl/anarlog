import { useRouter } from "expo-router";
import { useRef } from "react";
import { Alert } from "react-native";

import {
  beginMobileCapture,
  endMobileCapture,
  getMobileCaptureActive,
  stopMobileCapture,
} from "@/audio/capture-lifecycle";
import { createSession } from "@/data/session";
import { captureOperationalError } from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";
import {
  consumePendingQuickAction,
  subscribeQuickActions,
} from "@/quick-actions";
import { markStartListeningShortcutRan } from "@/quick-actions/action-button-setup";

export function QuickActionLifecycle({
  accountUserId,
  locked,
}: {
  accountUserId: string | null;
  locked: boolean;
}) {
  const router = useRouter();
  // The quick-action subscription keeps the first render's handler.
  const lockedRef = useRef(locked);
  lockedRef.current = locked;
  const busyRef = useRef(false);
  const queuedToggleRef = useRef(false);

  const runToggle = async () => {
    busyRef.current = true;
    try {
      if (getMobileCaptureActive()) {
        await stopMobileCapture();
        return;
      }
      if (lockedRef.current) {
        Alert.alert("Recording requires Anarlog Pro");
        return;
      }

      const sessionId = await createSession({
        entryPoint: "start_listening",
        ownerUserId: accountUserId ?? undefined,
      });
      beginMobileCapture(sessionId);
      try {
        router.push(`/note/${sessionId}?listen=1`);
      } catch (error) {
        endMobileCapture(sessionId);
        throw error;
      }
    } catch (error) {
      captureOperationalError(error, {
        operation: "quick_action_toggle_listening",
      });
    } finally {
      busyRef.current = false;
      if (queuedToggleRef.current) {
        queuedToggleRef.current = false;
        void runToggle();
      }
    }
  };

  const handleAction = () => {
    const action = consumePendingQuickAction();
    if (action !== "toggle_listening") return;
    if (lockedRef.current && !getMobileCaptureActive()) {
      Alert.alert("Recording requires Anarlog Pro");
      return;
    }
    void markStartListeningShortcutRan();
    if (busyRef.current) {
      queuedToggleRef.current = !queuedToggleRef.current;
      return;
    }
    void runToggle();
  };

  useMountEffect(() => {
    const unsubscribe = subscribeQuickActions(handleAction);
    handleAction();
    return unsubscribe;
  });

  return null;
}
