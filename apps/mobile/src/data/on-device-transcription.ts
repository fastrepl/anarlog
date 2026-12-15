import { Platform } from "react-native";

import SpeechTranscriber from "../../modules/speech-transcriber";

export type OnDeviceAssetState = {
  locale: string | null;
  status: "unsupported" | "not_installed" | "downloading" | "installed";
  progress?: number | null;
  totalBytes?: number | null;
  completedBytes?: number | null;
  error?: string | null;
};

type OnDeviceTranscription = {
  locale: string;
  durationSeconds: number;
  text: string;
  words: { text: string; start: number; end: number }[];
};

export function isOnDeviceTranscriptionAvailable(): boolean {
  if (Platform.OS !== "ios" || !SpeechTranscriber) return false;
  try {
    return SpeechTranscriber.isAvailable();
  } catch {
    return false;
  }
}

export async function onDeviceAssetState(
  language: string,
): Promise<OnDeviceAssetState> {
  if (!isOnDeviceTranscriptionAvailable() || !SpeechTranscriber)
    return { locale: null, status: "unsupported" };
  return JSON.parse(
    await SpeechTranscriber.assetState(language),
  ) as OnDeviceAssetState;
}

export async function downloadOnDeviceAssets(language: string): Promise<void> {
  if (!SpeechTranscriber)
    throw new Error("On-device transcription isn't available on this device.");
  await SpeechTranscriber.downloadAssets(language);
}

let queue: Promise<unknown> = Promise.resolve();

export function transcribeOnDevice(
  uri: string,
  language: string,
  job: string,
): Promise<unknown> {
  const run = queue.then(() => transcribeNow(uri, language, job));
  queue = run.catch(() => {});
  return run;
}

export function finishOnDeviceTranscription(job: string): void {
  SpeechTranscriber?.finishTranscription(job);
}

async function transcribeNow(
  uri: string,
  language: string,
  job: string,
): Promise<unknown> {
  if (!isOnDeviceTranscriptionAvailable() || !SpeechTranscriber)
    throw Object.assign(
      new Error("On-device transcription isn't available on this device."),
      { code: "on_device_unavailable" },
    );
  const result = JSON.parse(
    await SpeechTranscriber.transcribeFile(uri, language, job),
  ) as OnDeviceTranscription;
  return {
    results: {
      channels: [
        {
          alternatives: [
            {
              transcript: result.text,
              words: result.words.map((word) => ({
                word: word.text,
                punctuated_word: word.text,
                start: word.start,
                end: word.end,
              })),
            },
          ],
        },
      ],
    },
  };
}
