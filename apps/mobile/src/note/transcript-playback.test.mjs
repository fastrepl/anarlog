import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

import { hasActiveSessionAudioReader } from "../audio/audio-file-readers.ts";

const mocks = {
  "expo-audio": `export const useAudioPlayer = () => globalThis.fixturePlayer;
    export const useAudioPlayerStatus = player => player;`,
  react: `export const useRef = current => ({current});
    export const useImperativeHandle = (ref, create) => { ref.current = create(); };`,
  "@/lib/use-mount-effect": `export function useMountEffect(mount) {
    globalThis.unmountPlayback = mount();
  }`,
  "@/lib/error-reporting": `export const captureOperationalError = error => { throw error };`,
};

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@/audio/audio-file-readers")
      return next("../audio/audio-file-readers.ts", context);
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});

const { TranscriptPlayback } = await import("./transcript-playback.ts");

test("leaving Transcript during a replay releases the file and never restarts audio", async () => {
  const seek = Promise.withResolvers();
  const player = (globalThis.fixturePlayer = {
    playing: false,
    currentTime: 5,
    duration: 5,
    seekTo: () => seek.promise,
    play() {
      this.playing = true;
    },
    addListener: () => ({ remove() {} }),
  });
  const ref = {};
  TranscriptPlayback({
    ref,
    source: {
      sessionId: "s",
      relativePath: "sample.wav",
      uri: "file:///sample.wav",
    },
    children: () => null,
  });
  const replay = ref.current();
  assert.ok(hasActiveSessionAudioReader("s", "sample.wav"));
  globalThis.unmountPlayback();
  seek.resolve();
  await replay;
  assert.equal(player.playing, false);
  assert.equal(hasActiveSessionAudioReader("s", "sample.wav"), false);
});
