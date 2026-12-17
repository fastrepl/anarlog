import { useAudioPlayer, useAudioPlayerStatus } from "expo-audio";
import { useImperativeHandle, useRef, type ReactNode, type Ref } from "react";
import { Keyboard, Platform } from "react-native";

import { retainSessionAudioReader } from "@/audio/audio-file-readers";
import { getMobileCaptureActive } from "@/audio/capture-lifecycle";
import { captureOperationalError } from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";

export type PlaybackSource = {
  sessionId: string;
  relativePath: string;
  uri: string;
  key: string;
};

export function TranscriptPlayback({
  ref,
  source,
  children,
}: {
  ref?: Ref<() => void>;
  source: PlaybackSource;
  children: (action: {
    playing: boolean;
    label: string;
    toggle: () => void;
  }) => ReactNode;
}) {
  const player = useAudioPlayer(source.uri);
  const { playing } = useAudioPlayerStatus(player);
  const pendingSeek = useRef<Promise<void> | null>(null);

  useMountEffect(() => {
    const release = retainSessionAudioReader(
      source.sessionId,
      source.relativePath,
    );
    const keyboard = Keyboard.addListener(
      Platform.OS === "ios" ? "keyboardWillShow" : "keyboardDidShow",
      () => {
        pendingSeek.current = null;
        player.pause();
      },
    );
    let lastError: string | null = null;
    const subscription = player.addListener(
      "playbackStatusUpdate",
      (nextStatus) => {
        const errorKey = nextStatus.error
          ? nextStatus.error
          : nextStatus.mediaServicesDidReset
            ? "media_services_reset"
            : null;
        if (!errorKey || errorKey === lastError) return;

        lastError = errorKey;
        captureOperationalError(
          new Error(nextStatus.error ?? "Audio media services reset"),
          {
            operation: nextStatus.mediaServicesDidReset
              ? "audio_playback_media_services_reset"
              : "audio_playback",
            level: nextStatus.mediaServicesDidReset ? "warning" : "error",
          },
        );
      },
    );
    return () => {
      pendingSeek.current = null;
      keyboard.remove();
      subscription.remove();
      release();
    };
  });

  const toggle = async () => {
    if (pendingSeek.current || getMobileCaptureActive()) return;
    try {
      if (player.playing) {
        player.pause();
        return;
      }
      if (player.duration > 0 && player.currentTime >= player.duration - 0.05) {
        const seek = player.seekTo(0);
        pendingSeek.current = seek;
        try {
          await seek;
          if (pendingSeek.current !== seek || getMobileCaptureActive()) return;
        } finally {
          if (pendingSeek.current === seek) pendingSeek.current = null;
        }
      }
      player.play();
    } catch (error) {
      captureOperationalError(error, { operation: "audio_playback_control" });
    }
  };
  useImperativeHandle(ref, () => toggle);

  return children({
    playing,
    label: playing ? "Pause audio" : "Play audio",
    toggle,
  });
}
