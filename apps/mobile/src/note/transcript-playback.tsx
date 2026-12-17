import { useAudioPlayer, useAudioPlayerStatus } from "expo-audio";
import { useImperativeHandle, useRef, type ReactNode, type Ref } from "react";

import { retainSessionAudioReader } from "@/audio/audio-file-readers";
import { captureOperationalError } from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";

export type PlaybackSource = {
  sessionId: string;
  relativePath: string;
  uri: string;
  createdAt: string;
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
  const seeking = useRef(false);

  useMountEffect(() => {
    const release = retainSessionAudioReader(
      source.sessionId,
      source.relativePath,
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
      seeking.current = false;
      subscription.remove();
      release();
    };
  });

  const toggle = async () => {
    if (seeking.current) return;
    try {
      if (player.playing) {
        player.pause();
        return;
      }
      if (player.duration > 0 && player.currentTime >= player.duration - 0.05) {
        seeking.current = true;
        await player.seekTo(0);
        if (!seeking.current) return;
      }
      player.play();
    } catch (error) {
      captureOperationalError(error, { operation: "audio_playback_control" });
    } finally {
      seeking.current = false;
    }
  };
  useImperativeHandle(ref, () => toggle);

  return children({
    playing,
    label: playing ? "Pause audio" : "Play audio",
    toggle,
  });
}
