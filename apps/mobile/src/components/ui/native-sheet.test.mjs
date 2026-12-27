import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import ts from "typescript";

const fixture = (globalThis.nativeSheetFixture = {
  states: [],
  index: 0,
  dirty: false,
  ref: { current: null },
});

const mocks = {
  "@expo/ui/jetpack-compose": `export const Column = "Column", Host = "Host", ModalBottomSheet = "ModalBottomSheet", RNHostView = "RNHostView";`,
  "@expo/ui/jetpack-compose/modifiers": `export const fillMaxHeight = () => {}, padding = () => {};`,
  react: `const f = globalThis.nativeSheetFixture;
    export const useRef = () => f.ref;
    export const useState = (initial) => {
      const index = f.index++;
      f.states[index] ??= { value: initial };
      const state = f.states[index];
      return [state.value, (next) => {
        state.value = typeof next === "function" ? next(state.value) : next;
        f.dirty = true;
      }];
    };`,
  "react/jsx-runtime": `export const jsx = (type, props, key) => ({ type, props, key });
    export const jsxs = jsx;`,
  "react-native": `export const View = "View";`,
  "@/constants/theme": `export const Spacing = {};`,
  "@/lib/use-mount-effect": `export const useMountEffect = (effect) => effect();`,
  "@/settings/theme-provider": `export const useAppColorScheme = () => "light";`,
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
  load(url, context, next) {
    if (!url.endsWith(".tsx")) return next(url, context);
    return {
      format: "module",
      shortCircuit: true,
      source: ts.transpileModule(readFileSync(new URL(url), "utf8"), {
        compilerOptions: {
          jsx: ts.JsxEmit.ReactJSX,
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
        },
      }).outputText,
    };
  },
});

const { NativeSheet } = await import("./native-sheet.android.tsx");

test("a sheet reopened during its closing animation ends up on screen", async () => {
  let native = null;
  let closing = false;
  let finishHiding;

  function render(visible) {
    let tree;
    do {
      fixture.index = 0;
      fixture.dirty = false;
      tree = NativeSheet({ visible, onClose() {}, children: "content" });
    } while (fixture.dirty);
    const sheet = tree?.props.children;
    if (!sheet) {
      native = null;
      return;
    }
    if (!native || native.key !== sheet.key) {
      const opened = { key: sheet.key, shown: true };
      native = opened;
      fixture.ref.current = {
        hide: () =>
          new Promise((resolve) => {
            finishHiding = () => {
              opened.shown = false;
              resolve();
            };
          }),
      };
    }
    native.content = sheet.props.children.props.children.props.children;
    const wasClosing = closing;
    closing = native.content !== "content";
    if (closing && !wasClosing) native.content.type(native.content.props);
  }

  render(true);
  render(false);
  render(true);
  finishHiding();
  await new Promise(setImmediate);
  render(true);

  assert.equal(native.shown, true);
  assert.equal(native.content, "content");

  render(false);
  finishHiding();
  await new Promise(setImmediate);
  render(false);

  assert.equal(native, null);
});
