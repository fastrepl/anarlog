import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

import { hasActiveSessionAudioReader } from "../audio/audio-file-readers.ts";
import {
  endMobileCapture,
  reserveMobileCapture,
} from "../audio/capture-lifecycle.ts";

const mocks = {
  "expo-audio": `export const useAudioPlayer = () => globalThis.fixturePlayer;
    export const useAudioPlayerStatus = player => player;`,
  react: `export const useRef = current => ({current});
    export const useImperativeHandle = (ref, create) => { ref.current = create(); };`,
  "react-native": `export const Platform = { OS: "ios" };
    export const Keyboard = { addListener(event, notify) {
      globalThis.showKeyboard = notify;
      return { remove() {} };
    }};`,
  "@/lib/use-mount-effect": `export function useMountEffect(mount) {
    globalThis.unmountPlayback = mount();
  }`,
  "@/lib/error-reporting": `export const captureOperationalError = error => { throw error };`,
};

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@/audio/audio-file-readers")
      return next("../audio/audio-file-readers.ts", context);
    if (specifier === "@/audio/capture-lifecycle")
      return next("../audio/capture-lifecycle.ts", context);
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});

const { TranscriptPlayback } = await import("./transcript-playback.ts");

function mountPlayback() {
  const seek = Promise.withResolvers();
  const player = (globalThis.fixturePlayer = {
    playing: false,
    currentTime: 5,
    duration: 5,
    seekTo: () => seek.promise,
    play() {
      this.playing = true;
    },
    pause() {
      this.playing = false;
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
  return { player, seek, toggle: ref.current };
}

test("leaving Transcript during a replay releases the file and never restarts audio", async () => {
  const { player, seek, toggle } = mountPlayback();
  const replay = toggle();
  assert.ok(hasActiveSessionAudioReader("s", "sample.wav"));
  globalThis.unmountPlayback();
  seek.resolve();
  await replay;
  assert.equal(player.playing, false);
  assert.equal(hasActiveSessionAudioReader("s", "sample.wav"), false);
});

test("a capture reservation on a different note blocks a pending replay", async () => {
  const { player, seek, toggle } = mountPlayback();
  const replay = toggle();
  reserveMobileCapture("other");
  try {
    seek.resolve();
    await replay;
    assert.equal(player.playing, false);
  } finally {
    globalThis.unmountPlayback();
    endMobileCapture("other");
  }
});

test("editing the title pauses playback without losing the current position", async () => {
  const { player, toggle } = mountPlayback();
  player.currentTime = 2;
  await toggle();
  assert.equal(player.playing, true);
  globalThis.showKeyboard();
  assert.equal(player.playing, false);
  await toggle();
  assert.equal(player.playing, true);
  assert.equal(player.currentTime, 2);
  globalThis.unmountPlayback();
});
