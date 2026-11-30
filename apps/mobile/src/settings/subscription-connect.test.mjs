import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { beforeEach, test } from "node:test";
import ts from "typescript";

const fixture = (globalThis.subscriptionScreenFixture = {
  released: false,
  cleanup: null,
  formValues: { code: "" },
  mutations: [],
  refs: [],
  refIndex: 0,
  mutationIndex: 0,
  cancelledQueries: [],
  invalidatedQueries: [],
  resetQueries: [],
  savedCredentials: [],
  savedSetups: [],
  saveCredentialGate: null,
  onSaveCredentialStart: null,
});
const mocks = {
  "@expo/ui": `export const Column = 'Column', Row = 'Row';
    export function useNativeState(initial = '') {
      let current = initial;
      return {
        get value() { return current; },
        set value(v) {
          if (globalThis.subscriptionScreenFixture.released)
            throw new Error('Cannot use shared object that was already released');
          current = v;
        },
      };
    }`,
  "@tanstack/react-form": `export function useForm() {
      const f = globalThis.subscriptionScreenFixture;
      return {
        reset() { f.formValues.code = ''; },
        setFieldValue(field, value) { f.formValues[field] = value; },
        state: { values: f.formValues },
      };
    }`,
  "@tanstack/react-query": `export function useMutation(options) {
      const f = globalThis.subscriptionScreenFixture;
      const index = f.mutationIndex++;
      const existing = f.mutations[index];
      const state = existing ?? { data: undefined, error: null, isPending: false, isSuccess: false, lastPromise: null };
      f.mutations[index] = state;
      return {
        get data() { return state.data; },
        get error() { return state.error; },
        get isPending() { return state.isPending; },
        get isSuccess() { return state.isSuccess; },
        reset() { state.data = undefined; state.error = null; state.isPending = false; state.isSuccess = false; },
        mutate() {
          state.isPending = true;
          state.error = null;
          state.isSuccess = false;
          state.lastPromise = Promise.resolve()
            .then(() => options.mutationFn())
            .then((result) => {
              state.data = result;
              state.isPending = false;
              state.isSuccess = true;
              options.onSuccess?.(result);
              options.onSettled?.(result, null);
              return result;
            })
            .catch((error) => {
              state.error = error;
              state.isPending = false;
              options.onSettled?.(undefined, error);
              throw error;
            });
          state.lastPromise.catch(() => {});
        },
      };
    }
    export function useQuery() { return {}; }
    export function useQueryClient() {
      const f = globalThis.subscriptionScreenFixture;
      return {
        cancelQueries: async (q) => { f.cancelledQueries.push(q.queryKey); },
        invalidateQueries: async (q) => { f.invalidatedQueries.push(q.queryKey); },
        resetQueries: async (q) => { f.resetQueries.push(q.queryKey); },
      };
    }`,
  "expo-crypto": `export const CryptoDigestAlgorithm = { SHA256: 'SHA-256' }, CryptoEncoding = { BASE64: 'base64' };
    export const digestStringAsync = async () => 'challenge-digest';
    export const getRandomBytes = (n) => new Uint8Array(n).fill(1);`,
  "expo-router": `export function useFocusEffect(effect) {
      const f = globalThis.subscriptionScreenFixture;
      if (!f.cleanup) f.cleanup = effect();
    }`,
  "expo/fetch": `export const fetch = globalThis.fetch;`,
  react: `export const useCallback = fn => fn;
    export function useRef(initial) {
      const f = globalThis.subscriptionScreenFixture;
      const index = f.refIndex++;
      if (!(index in f.refs)) f.refs[index] = { current: initial };
      return f.refs[index];
    }`,
  "react/jsx-runtime": `export const Fragment = 'Fragment';
    export const jsx = (type, props) => ({ type, props });
    export const jsxs = jsx;`,
  "react-native": `export const Linking = { openURL: async () => {} };`,
  "./fields": `export const Button = 'Button', Text = 'Text', TextInput = 'TextInput';`,
  "./providers": `export const readProviderSetup = async () => ({ provider: 'claude', model: '', baseUrl: '' });
    export const removeProviderKey = async () => {};
    export const saveProviderSetup = async (...args) => { globalThis.subscriptionScreenFixture.savedSetups.push(args); };`,
  "./subscription-access": `export const saveSubscriptionCredential = async (...args) => {
      const f = globalThis.subscriptionScreenFixture;
      f.savedCredentials.push(args);
      f.onSaveCredentialStart?.();
      if (f.saveCredentialGate) await f.saveCredentialGate;
    };`,
  "./subscription-oauth": `export const startSubscriptionConnect = async (_provider, _fetch, _signal, pkce) => ({
      kind: 'code',
      url: 'https://claude.ai/oauth/authorize',
      verifier: pkce.verifier,
      state: pkce.state,
    });
    export const completeClaudeConnect = async (_session, code) => ({ accessToken: 'tok-' + code });
    export const listSubscriptionModels = async () => ['claude-sonnet-4-6'];
    export const pollSubscriptionConnect = async () => null;`,
  "./theme-provider": `export const useColors = () => ({});`,
};
const component = new URL("./subscription-connect.tsx", import.meta.url);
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
    if (url === component.href)
      return {
        format: "module",
        shortCircuit: true,
        source: ts.transpileModule(readFileSync(component, "utf8"), {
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
const { SubscriptionConnect } = await import(component.href);

function renderConnect(props = {}) {
  fixture.refIndex = 0;
  fixture.mutationIndex = 0;
  return SubscriptionConnect({
    provider: "claude",
    account: "acct-1",
    connected: false,
    onSaved() {},
    ...props,
  });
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

beforeEach(() => {
  fixture.released = false;
  fixture.cleanup = null;
  fixture.formValues = { code: "" };
  fixture.mutations = [];
  fixture.refs = [];
  fixture.refIndex = 0;
  fixture.mutationIndex = 0;
  fixture.cancelledQueries = [];
  fixture.invalidatedQueries = [];
  fixture.resetQueries = [];
  fixture.savedCredentials = [];
  fixture.savedSetups = [];
  fixture.saveCredentialGate = null;
  fixture.onSaveCredentialStart = null;
});

test("leaving subscription sign-in after Expo releases its native input does not crash", () => {
  renderConnect({ account: null });
  fixture.released = true;
  assert.doesNotThrow(() => fixture.cleanup());
});

test("completing Claude sign-in saves credentials and handles unmounting the native input without crashing", async () => {
  let savedCalls = 0;
  const onSaved = () => {
    savedCalls += 1;
    // Simulates the completed sign-in dismissing the screen and releasing Expo's native input.
    fixture.released = true;
    fixture.cleanup();
  };

  let tree = renderConnect({ onSaved });
  const connectButton = findNodes(
    tree,
    (node) => node.type === "Button" && node.props.label === "Connect Claude",
  )[0];
  connectButton.props.onPress();
  await fixture.mutations[0].lastPromise;

  tree = renderConnect({ onSaved });
  const input = findNodes(tree, (node) => node.type === "TextInput")[0];
  const finishButton = findNodes(
    tree,
    (node) =>
      node.type === "Button" && node.props.label === "Finish connecting",
  )[0];
  input.props.onChangeText("auth-code#state");
  finishButton.props.onPress();
  await fixture.mutations[1].lastPromise;

  assert.equal(savedCalls, 1);
  assert.equal(fixture.savedCredentials.length, 1);
  assert.deepEqual(fixture.savedCredentials[0].slice(0, 3), [
    "acct-1",
    "claude",
    { accessToken: "tok-auth-code#state" },
  ]);
  assert.equal(fixture.savedSetups.length, 1);
  assert.equal(fixture.savedSetups[0][2].model, "claude-sonnet-4-6");
  // Re-rendering in the completed state unmounts the code TextInput cleanly.
  const doneTree = renderConnect({ onSaved });
  assert.equal(
    findNodes(doneTree, (node) => node.type === "TextInput").length,
    0,
  );
});

test("unmounting while Claude credentials are saving aborts without touching the released native input", async (t) => {
  const NativeAbortController = globalThis.AbortController;
  globalThis.AbortController = class extends NativeAbortController {
    constructor() {
      super();
      Object.defineProperty(this.signal, "throwIfAborted", {
        value: undefined,
      });
    }
  };
  t.after(() => {
    globalThis.AbortController = NativeAbortController;
  });

  let releaseSave;
  let saveStarted;
  const saveStartedPromise = new Promise((resolve) => {
    saveStarted = resolve;
  });
  fixture.saveCredentialGate = new Promise((resolve) => {
    releaseSave = resolve;
  });
  fixture.onSaveCredentialStart = saveStarted;

  let savedCalls = 0;
  let tree = renderConnect({
    onSaved() {
      savedCalls += 1;
    },
  });
  findNodes(
    tree,
    (node) => node.type === "Button" && node.props.label === "Connect Claude",
  )[0].props.onPress();
  await fixture.mutations[0].lastPromise;

  tree = renderConnect({
    onSaved() {
      savedCalls += 1;
    },
  });
  findNodes(tree, (node) => node.type === "TextInput")[0].props.onChangeText(
    "auth-code#midflight",
  );
  findNodes(
    tree,
    (node) =>
      node.type === "Button" && node.props.label === "Finish connecting",
  )[0].props.onPress();

  await saveStartedPromise;
  // Unmount and release Expo's native input while saveSubscriptionCredential is still in flight.
  fixture.released = true;
  assert.doesNotThrow(() => fixture.cleanup());
  releaseSave();

  await assert.rejects(
    fixture.mutations[1].lastPromise,
    (error) => error?.name === "AbortError",
  );
  assert.equal(savedCalls, 0);
  assert.equal(fixture.savedSetups.length, 0);
});
