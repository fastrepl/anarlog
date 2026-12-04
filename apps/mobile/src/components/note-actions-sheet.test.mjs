import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { beforeEach, test } from "node:test";
import ts from "typescript";

const fixture = (globalThis.noteActionsSheetFixture = {
  os: "ios",
  refs: [],
  refIndex: 0,
  mounted: false,
  cleanup: null,
  nextFrameId: 0,
  frames: new Map(),
  cancelledFrames: [],
});

const mocks = {
  "@expo/ui": `export const Host = 'Host';`,
  "@expo/ui/swift-ui": `export const BottomSheet = 'BottomSheet', Button = 'Button', Divider = 'Divider', HStack = 'HStack', Image = 'Image', Text = 'Text', VStack = 'VStack';`,
  "@expo/ui/swift-ui/modifiers": `const modifier = (...args) => args;
    export const buttonStyle = modifier, contentShape = modifier, font = modifier, foregroundStyle = modifier, frame = modifier, padding = modifier, presentationDragIndicator = modifier;
    export const shapes = { rectangle: modifier };`,
  "@expo/vector-icons": `export const Ionicons = 'Ionicons';`,
  react: `export function useRef(initial) {
      const f = globalThis.noteActionsSheetFixture;
      const index = f.refIndex++;
      if (!(index in f.refs)) f.refs[index] = { current: initial };
      return f.refs[index];
    }`,
  "react/jsx-runtime": `export const Fragment = 'Fragment';
    export const jsx = (type, props) => ({ type, props });
    export const jsxs = jsx;`,
  "react-native": `export const Modal = 'Modal', Pressable = 'Pressable', Text = 'Text', View = 'View';
    export const StyleSheet = { hairlineWidth: 1 };
    export const Platform = {
      get OS() { return globalThis.noteActionsSheetFixture.os; },
    };`,
  "react-native-safe-area-context": `export function useSafeAreaInsets() {
      return { top: 0, right: 0, bottom: 0, left: 0 };
    }`,
  "@/constants/theme": `export const CornerCurve = { squircle: 'continuous' };
    export const Radius = { sheet: 16, control: 8 };
    export const Spacing = { xs: 4, sm: 8, md: 16, lg: 24 };
    export const Typography = { bodyStrong: {} };`,
  "@/lib/use-mount-effect": `export function useMountEffect(effect) {
      const f = globalThis.noteActionsSheetFixture;
      if (!f.mounted) {
        f.mounted = true;
        f.cleanup = effect() ?? null;
      }
    }`,
  "@/settings/theme-provider": `export function createStyleHook(fn) {
      return () => fn({
        scrim: '#000',
        border: '#ccc',
        background: '#fff',
        ink: '#000',
        accentSurface: '#eee',
        alert: '#fee',
        destructive: '#f00',
        muted: '#666',
      });
    }
    export function useAppColorScheme() {
      return 'light';
    }
    export function useColors() {
      return { ink: '#000', muted: '#666', destructive: '#f00' };
    }`,
};

const component = new URL("./note-actions-sheet.tsx", import.meta.url);
const iosComponent = new URL("./note-actions-sheet.ios.tsx", import.meta.url);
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
    if (url === component.href || url === iosComponent.href)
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
    return next(url, context);
  },
});

const { NoteActionsSheet } = await import(component.href);
const { NoteActionsSheet: IosNoteActionsSheet } = await import(
  iosComponent.href
);

function renderSheet(props, Component = NoteActionsSheet) {
  fixture.refIndex = 0;
  return Component({
    canRecord: true,
    hasRecordingHistory: true,
    listening: false,
    onClose() {},
    onDelete() {},
    onExport() {},
    onImportRecording() {},
    onSelectFolder() {},
    onStartListening() {},
    onStopListening() {},
    onVersionHistory() {},
    visible: true,
    ...props,
  });
}

function unmountSheet() {
  fixture.cleanup?.();
  fixture.cleanup = null;
  fixture.mounted = false;
}

function resetInstance(os = "ios") {
  unmountSheet();
  fixture.os = os;
  fixture.refs = [];
  fixture.refIndex = 0;
  fixture.frames.clear();
  fixture.cancelledFrames = [];
}

function findNodes(node, predicate, out = []) {
  if (!node || typeof node !== "object") return out;
  if (Array.isArray(node)) {
    for (const child of node) findNodes(child, predicate, out);
    return out;
  }
  if (predicate(node)) out.push(node);
  if (node.props?.children) findNodes(node.props.children, predicate, out);
  return out;
}

function findButtonByLabel(tree, label) {
  return findNodes(tree, (node) => {
    if (node.type !== "Pressable" && node.type !== "Button") return false;
    return (
      findNodes(
        node,
        (child) => child.type === "Text" && child.props?.children === label,
      ).length > 0
    );
  })[0];
}

function flushFrames() {
  const callbacks = [...fixture.frames.values()];
  fixture.frames.clear();
  for (const callback of callbacks) callback(0);
}

beforeEach((t) => {
  const prevRaf = globalThis.requestAnimationFrame;
  const prevCancelRaf = globalThis.cancelAnimationFrame;
  fixture.os = "ios";
  fixture.refs = [];
  fixture.refIndex = 0;
  fixture.mounted = false;
  fixture.cleanup = null;
  fixture.nextFrameId = 0;
  fixture.frames = new Map();
  fixture.cancelledFrames = [];
  globalThis.requestAnimationFrame = (callback) => {
    const id = ++fixture.nextFrameId;
    fixture.frames.set(id, callback);
    return id;
  };
  globalThis.cancelAnimationFrame = (id) => {
    fixture.cancelledFrames.push(id);
    fixture.frames.delete(id);
  };
  t.after(() => {
    globalThis.requestAnimationFrame = prevRaf;
    globalThis.cancelAnimationFrame = prevCancelRaf;
  });
});

test("waits for Modal.onDismiss on iOS before running Resume listening and never wedges on cancel, reopen, or unmount", () => {
  let visible = true;
  let startCalls = 0;
  let closeCalls = 0;
  const props = () => ({
    visible,
    onClose() {
      closeCalls += 1;
      visible = false;
    },
    onStartListening() {
      startCalls += 1;
    },
  });

  let tree = renderSheet(props());
  findButtonByLabel(tree, "Resume listening").props.onPress();
  assert.equal(closeCalls, 1);
  assert.equal(visible, false);
  // Must not schedule requestAnimationFrame on iOS; UIKit has not dismissed the modal yet.
  assert.equal(fixture.frames.size, 0);
  flushFrames();
  assert.equal(startCalls, 0);

  tree = renderSheet(props());
  assert.equal(typeof tree.props.onDismiss, "function");
  tree.props.onDismiss();
  assert.equal(startCalls, 1);

  // Explicit cancel before onDismiss clears the pending callback without wedging future taps.
  visible = true;
  tree = renderSheet(props());
  findButtonByLabel(tree, "Resume listening").props.onPress();
  tree.props.onRequestClose();
  tree = renderSheet(props());
  tree.props.onDismiss();
  assert.equal(startCalls, 1);

  // Re-opening before a stale onDismiss cancels the prior action and ignores the stale dismiss.
  visible = true;
  tree = renderSheet(props());
  findButtonByLabel(tree, "Resume listening").props.onPress();
  tree = renderSheet(props());
  visible = true;
  tree = renderSheet(props());
  tree.props.onDismiss();
  assert.equal(startCalls, 1);

  // Subsequent normal selection still works after cancellation and reopen.
  findButtonByLabel(tree, "Resume listening").props.onPress();
  tree = renderSheet(props());
  tree.props.onDismiss();
  assert.equal(startCalls, 2);

  // Unmounting while dismissing drops the pending callback.
  visible = true;
  tree = renderSheet(props());
  findButtonByLabel(tree, "Resume listening").props.onPress();
  tree = renderSheet(props());
  unmountSheet();
  tree.props.onDismiss();
  assert.equal(startCalls, 2);
});

test("defers actions via requestAnimationFrame on Android and cancels pending frames on unmount", () => {
  fixture.os = "android";
  let visible = true;
  let startCalls = 0;
  let folderCalls = 0;
  const props = () => ({
    visible,
    onClose() {
      visible = false;
    },
    onStartListening() {
      startCalls += 1;
    },
    onSelectFolder() {
      folderCalls += 1;
    },
  });

  let tree = renderSheet(props());
  assert.equal(tree.props.onDismiss, undefined);
  findButtonByLabel(tree, "Resume listening").props.onPress();
  assert.equal(visible, false);
  assert.equal(startCalls, 0);
  assert.equal(fixture.frames.size, 1);

  flushFrames();
  assert.equal(startCalls, 1);

  // Unmounting before the animation frame runs cancels the pending action.
  visible = true;
  tree = renderSheet(props());
  findButtonByLabel(tree, "Folder").props.onPress();
  assert.equal(fixture.frames.size, 1);
  unmountSheet();
  assert.equal(fixture.cancelledFrames.length, 1);
  flushFrames();
  assert.equal(folderCalls, 0);
});

test("preserves Stop listening across dismissal even if listening flips to false before dismiss completes", () => {
  // Fallback Modal sheet on iOS (Modal.onDismiss)
  let visible = true;
  let listening = true;
  let startCalls = 0;
  let stopCalls = 0;
  const props = () => ({
    visible,
    listening,
    onClose() {
      visible = false;
    },
    onStartListening() {
      startCalls += 1;
    },
    onStopListening() {
      stopCalls += 1;
    },
  });

  let tree = renderSheet(props());
  findButtonByLabel(tree, "Stop listening").props.onPress();
  assert.equal(visible, false);
  assert.equal(startCalls, 0);
  assert.equal(stopCalls, 0);

  listening = false;
  tree = renderSheet(props());
  tree.props.onDismiss();
  assert.equal(stopCalls, 1);
  assert.equal(startCalls, 0);

  // Fallback Modal sheet on Android (requestAnimationFrame)
  resetInstance("android");
  visible = true;
  listening = true;
  startCalls = 0;
  stopCalls = 0;

  tree = renderSheet(props());
  findButtonByLabel(tree, "Stop listening").props.onPress();
  assert.equal(visible, false);
  assert.equal(fixture.frames.size, 1);

  listening = false;
  renderSheet(props());
  flushFrames();
  assert.equal(stopCalls, 1);
  assert.equal(startCalls, 0);

  // Native iOS SwiftUI BottomSheet (note-actions-sheet.ios.tsx)
  resetInstance("ios");
  visible = true;
  listening = true;
  startCalls = 0;
  stopCalls = 0;

  tree = renderSheet(props(), IosNoteActionsSheet);
  findButtonByLabel(tree, "Stop listening").props.onPress();
  assert.equal(visible, false);
  assert.equal(startCalls, 0);
  assert.equal(stopCalls, 0);

  listening = false;
  tree = renderSheet(props(), IosNoteActionsSheet);
  const bottomSheet = findNodes(tree, (node) => node.type === "BottomSheet")[0];
  bottomSheet.props.onDismiss();
  assert.equal(stopCalls, 1);
  assert.equal(startCalls, 0);
});
