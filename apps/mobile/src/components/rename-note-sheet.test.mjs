import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import ts from "typescript";

const fixture = (globalThis.renameSheetFixture = {});

const mocks = {
  "@tanstack/react-form": `export function useForm({ onSubmit }) {
      const f = globalThis.renameSheetFixture;
      const handleSubmit = () => onSubmit({ value: { title: f.title } });
      return { store: null, Field: "Field", handleSubmit };
    }
    export const useStore = () => globalThis.renameSheetFixture.title;`,
  "@tanstack/react-query": `export function useMutation({ onSuccess }) {
      const f = globalThis.renameSheetFixture;
      const mutate = (title) => {
        f.isPending = true;
        f.finishSave = () => {
          f.isPending = false;
          f.saved = title;
          onSuccess();
        };
      };
      return { isPending: f.isPending, error: null, mutate };
    }`,
  react: `export const useState = (value) => [value, () => {}];
    export const useRef = (current) =>
      (globalThis.renameSheetFixture.ref ??= { current });`,
  "react/jsx-runtime": `export const jsx = (type, props) => ({ type, props });
    export const jsxs = jsx;`,
  "react-native": `export const KeyboardAvoidingView = "KeyboardAvoidingView", Modal = "Modal", Pressable = "Pressable", ScrollView = "ScrollView", Text = "Text", TextInput = "TextInput", View = "View";
    export const Platform = { OS: "ios" };
    export const StyleSheet = {};
    export const useWindowDimensions = () => ({ height: 844 });`,
  "react-native-gesture-handler": `export const GestureDetector = "GestureDetector", GestureHandlerRootView = "GestureHandlerRootView";
    export const Gesture = {
      Pan() {
        const pan = {};
        for (const name of ["activeOffsetY", "failOffsetX", "onUpdate", "onEnd"])
          pan[name] = (value) => {
            pan["$" + name] = value;
            return pan;
          };
        return pan;
      },
    };`,
  "react-native-reanimated": `const f = globalThis.renameSheetFixture;
    export default { View: "Animated.View" };
    export const useAnimatedStyle = () => null;
    export const useSharedValue = () => ({
      get: () => f.offset,
      set(value) {
        if (typeof value === "number") f.offset = value;
        else f.animation = value;
      },
    });
    export const withTiming = (to, _config, done) => ({ to, done });`,
  "react-native-safe-area-context": `export const useSafeAreaInsets = () => ({ top: 0, bottom: 0 });`,
  "react-native-worklets": `export const scheduleOnRN = (fn, ...args) => fn(...args);`,
  "@/components/ui/button": `export const Button = "Button";`,
  "@/constants/theme": `export const ControlSize = {}, CornerCurve = {}, HEADING_MAX_SCALE = 2, MonoFont = "", Radius = {}, Spacing = {}, Typography = {};`,
  "@/data/session": `export const saveSessionTitle = () => {};`,
  "@/lib/use-keyboard-visible": `export const useKeyboardVisible = () => true;`,
  "@/settings/theme-provider": `export const createStyleHook = () => () => ({});
    export const useColors = () => ({});`,
};
const sources = {
  "@/components/ui/panel-modal": new URL(
    "./ui/panel-modal.tsx",
    import.meta.url,
  ).href,
  "@/note/rename-title": new URL("../note/rename-title.ts", import.meta.url)
    .href,
};

registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (sources[specifier])
      return { url: sources[specifier], shortCircuit: true };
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

const { RenameNoteSheet } = await import("./rename-note-sheet.tsx");

function find(node, match) {
  if (Array.isArray(node)) return node.map((n) => find(n, match)).find(Boolean);
  if (!node?.props) return undefined;
  return match(node) ? node : find(node.props.children, match);
}

function open() {
  Object.assign(fixture, {
    title: "Weekly sync",
    isPending: false,
    saved: null,
    ref: undefined,
    offset: 0,
    animation: null,
  });
  let closed = 0;
  const render = () => {
    const sheet = RenameNoteSheet({
      session: { id: "note", title: "Weekly sync" },
      onClose: () => closed++,
    });
    return { sheet, panel: sheet.type(sheet.props) };
  };
  let view = render();
  return {
    closed: () => closed,
    type(title) {
      fixture.title = title;
      view = render();
    },
    submit() {
      find(
        view.sheet,
        (node) => node.props.testID === "rename-note-save",
      ).props.onPress();
      view = render();
    },
    release(event = { translationY: 200, velocityY: 0 }) {
      const { gesture } = find(
        view.panel,
        (node) => node.type === "GestureDetector",
      ).props;
      gesture.$onUpdate(event);
      gesture.$onEnd(event, true);
    },
    settle() {
      const { to, done } = fixture.animation;
      fixture.animation = null;
      fixture.offset = to;
      done?.(true);
    },
  };
}

test("a pull closes an untouched Rename only when its slide ends", () => {
  const sheet = open();
  sheet.release();
  assert.equal(sheet.closed(), 0);
  sheet.settle();
  assert.equal(sheet.closed(), 1);
});

for (const [change, title] of [
  ["typing", "Weekly sync, moved"],
  ["clearing the title", ""],
])
  test(`${change} during the closing slide brings Rename back with the draft`, () => {
    const sheet = open();
    sheet.release();
    sheet.type(title);
    sheet.settle();
    assert.equal(sheet.closed(), 0);
    sheet.settle();
    assert.equal(fixture.offset, 0);
    assert.equal(fixture.title, title);
    sheet.release();
    sheet.settle();
    assert.equal(sheet.closed(), 0);
    assert.equal(fixture.offset, 0);
  });

test("a save started during the closing slide keeps Rename open until it lands", () => {
  const sheet = open();
  sheet.release();
  sheet.type("Weekly sync, moved");
  sheet.submit();
  sheet.settle();
  sheet.settle();
  assert.equal(sheet.closed(), 0);
  assert.equal(fixture.offset, 0);
  fixture.finishSave();
  assert.equal(sheet.closed(), 1);
  assert.equal(fixture.saved, "Weekly sync, moved");
});
