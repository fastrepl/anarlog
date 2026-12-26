import { createAudioPlayer } from "expo-audio";
import { FileMode, type File } from "expo-file-system";

import { recoverableWav, WAV_HEADER_BYTES } from "@/audio/pcm-wav";

const LOAD_TIMEOUT_MS = 10_000;

function wavDurationSeconds(file: File): number | null {
  const reader = file.open(FileMode.ReadOnly);
  try {
    const wav = recoverableWav(reader.readBytes(WAV_HEADER_BYTES), file.size);
    return wav && wav.dataBytes / (wav.sampleRate * wav.channels * 2);
  } finally {
    reader.close();
  }
}

export async function audioDurationSeconds(file: File): Promise<number | null> {
  const wavSeconds = wavDurationSeconds(file);
  if (wavSeconds !== null) return wavSeconds;
  const player = createAudioPlayer(file.uri);
  try {
    return await new Promise((resolve) => {
      const finish = () => {
        clearTimeout(timer);
        subscription.remove();
        const seconds = player.duration;
        resolve(Number.isFinite(seconds) && seconds > 0 ? seconds : null);
      };
      const timer = setTimeout(finish, LOAD_TIMEOUT_MS);
      const subscription = player.addListener(
        "playbackStatusUpdate",
        ({ isLoaded, error }) => {
          if (isLoaded || error) finish();
        },
      );
      if (player.isLoaded) finish();
    });
  } finally {
    player.remove();
  }
}
