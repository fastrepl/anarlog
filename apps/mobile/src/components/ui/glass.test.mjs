import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

const fixture = (globalThis.glassFixture = {
  reduceTransparency: true,
  listeners: new Map(),
  subscribers: [],
});

const mocks = {
  "expo-glass-effect": `export const isLiquidGlassAvailable = () => true;
    export const isGlassEffectAPIAvailable = () => true;`,
  react: `export function useSyncExternalStore(subscribe, getSnapshot) {
      globalThis.glassFixture.subscribers.push(subscribe);
      return getSnapshot();
    }`,
  "react-native": `export const AccessibilityInfo = {
      isReduceTransparencyEnabled: () =>
        Promise.resolve(globalThis.glassFixture.reduceTransparency),
      addEventListener: (name, listener) => {
        globalThis.glassFixture.listeners.set(name, listener);
        return { remove() {} };
      },
    };`,
};

registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});

const { useGlass } = await import("./glass.ts");

test("Reduce Transparency keeps controls off glass until it is turned off", async () => {
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(useGlass(), false);

  let notified = 0;
  fixture.subscribers.at(-1)(() => notified++);
  fixture.listeners.get("reduceTransparencyChanged")(false);

  assert.equal(notified, 1);
  assert.equal(useGlass(), true);
});
