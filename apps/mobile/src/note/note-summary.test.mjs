import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { beforeEach, test } from "node:test";
import ts from "typescript";

const fixture = (globalThis.noteSummaryFixture = {
  now: 100,
  canSummarize: true,
  canTranscribe: true,
  summaryState: undefined,
  transcriptionState: "idle",
  consentHandler: async () => "allowed",
  summarizeHandler: async () => {},
  summarizeCalls: [],
  skippedCalls: [],
  operationalErrors: [],
  refs: [],
  refIndex: 0,
  mutations: [],
  mutationIndex: 0,
});

const mocks = {
  "@tanstack/react-query": `export function useQuery() { return {}; }
    export function useMutation(options) {
      const f = globalThis.noteSummaryFixture;
      const index = f.mutationIndex++;
      const existing = f.mutations[index];
      const state = existing ?? {
        data: undefined,
        error: null,
        isPending: false,
        submittedAt: 0,
        lastPromise: null,
      };
      f.mutations[index] = state;
      return {
        get data() { return state.data; },
        get error() { return state.error; },
        get isPending() { return state.isPending; },
        get submittedAt() { return state.submittedAt; },
        mutate() {
          state.isPending = true;
          state.error = null;
          state.submittedAt = ++f.now;
          state.lastPromise = Promise.resolve()
            .then(() => options.mutationFn())
            .then((result) => {
              state.data = result;
              state.isPending = false;
              return result;
            })
            .catch((error) => {
              state.error = error;
              state.isPending = false;
              throw error;
            });
          state.lastPromise.catch(() => {});
        },
      };
    }`,
  "expo-router": `export function useRouter() { return { push() {} }; }`,
  react: `export function useRef(initial) {
      const f = globalThis.noteSummaryFixture;
      const index = f.refIndex++;
      if (!(index in f.refs)) f.refs[index] = { current: initial };
      return f.refs[index];
    }`,
  "react/jsx-runtime": `export const Fragment = 'Fragment';
    export const jsx = (type, props) => ({ type, props });
    export const jsxs = jsx;`,
  "react-native": `export const ScrollView = 'ScrollView', Text = 'Text', View = 'View';`,
  "@/auth/context": `export function useAuth() {
      return { session: { user: { id: 'acct-1' } }, billing: { isPro: true }, bypass: false };
    }`,
  "@/components/markdown-view": `export const MarkdownView = 'MarkdownView';`,
  "@/components/remote-audio-card": `export const RemoteAudioCard = 'RemoteAudioCard';`,
  "@/components/ui/button": `export const Button = 'Button';`,
  "@/constants/theme": `export const Spacing = { sm: 8, md: 16, lg: 24 };
    export const Typography = { section: {}, body: {}, caption: {} };`,
  "@/data/summarize": `export class SummarySkippedError extends Error {
      constructor(reason) {
        super("Summary wasn't generated. " + reason + ".");
        this.reason = reason;
        this.name = 'SummarySkippedError';
      }
    }
    export function notifySummarySkipped(sessionId, error) {
      globalThis.noteSummaryFixture.skippedCalls.push({ sessionId, error });
    }
    export function summarizeSession(sessionId, options) {
      globalThis.noteSummaryFixture.summarizeCalls.push({ sessionId, options });
      return globalThis.noteSummaryFixture.summarizeHandler(sessionId, options);
    }
    export function summaryRecoveryOptions() { return { queryKey: ['recovery'] }; }
    export function useSessionSummaryState() {
      return globalThis.noteSummaryFixture.summaryState;
    }`,
  "@/data/transcribe": `export function transcribeSession() { return Promise.resolve(); }
    export function useTranscriptionState() {
      return globalThis.noteSummaryFixture.transcriptionState;
    }`,
  "@/lib/error-reporting": `export function captureOperationalError(error, context) {
      globalThis.noteSummaryFixture.operationalErrors.push({ error, context });
    }`,
  "@/settings/ai-consent": `export function requestAiDataSharingConsent(args) {
      return globalThis.noteSummaryFixture.consentHandler(args);
    }`,
  "@/settings/ai-consent-model": `export class AiConsentRequiredError extends Error {}`,
  "@/settings/theme-provider": `export function createStyleHook(fn) {
      return () => fn({ ink: '#000', accent: '#f00' });
    }`,
  "@/settings/use-provider-access": `export function useProviderAccess(kind) {
      const f = globalThis.noteSummaryFixture;
      return kind === 'llm' ? f.canSummarize : f.canTranscribe;
    }`,
};

const component = new URL("./note-summary.tsx", import.meta.url);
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

const { DESKTOP_TRANSCRIPTION_NOTE, NoteSummary } = await import(
  component.href
);
const { SummarySkippedError } = await import("@/data/summarize");

function renderSummary(props = {}) {
  fixture.refIndex = 0;
  fixture.mutationIndex = 0;
  return NoteSummary({
    sessionId: "session-1",
    active: false,
    visible: true,
    summary: null,
    hasTranscript: true,
    audio: {
      data: null,
      availableLocally: false,
      restore: {},
    },
    onBeforeGenerate() {},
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

function findAlerts(tree) {
  return findNodes(
    tree,
    (node) => node.type === "Text" && node.props?.accessibilityRole === "alert",
  );
}

function findSummaryButton(tree) {
  return findNodes(tree, (node) => node.type === "Button")[0];
}

beforeEach(() => {
  fixture.now = 100;
  fixture.canSummarize = true;
  fixture.canTranscribe = true;
  fixture.summaryState = undefined;
  fixture.transcriptionState = "idle";
  fixture.consentHandler = async () => "allowed";
  fixture.summarizeHandler = async () => {};
  fixture.summarizeCalls = [];
  fixture.skippedCalls = [];
  fixture.operationalErrors = [];
  fixture.refs = [];
  fixture.refIndex = 0;
  fixture.mutations = [];
  fixture.mutationIndex = 0;
});

test("surfaces a recoverable alert when summary AI consent rejects, stays silent on decline, and recovers on retry", async () => {
  fixture.consentHandler = async () => {
    throw new Error("Enter a model ID.");
  };

  let tree = renderSummary();
  findSummaryButton(tree).props.onPress();
  await assert.rejects(fixture.mutations[0].lastPromise, /Enter a model ID\./);

  tree = renderSummary();
  const alerts = findAlerts(tree);
  assert.equal(alerts.length, 1);
  assert.equal(alerts[0].props.children, "Enter a model ID.");
  assert.equal(findSummaryButton(tree).props.label, "Retry summary");
  assert.equal(fixture.summarizeCalls.length, 0);
  assert.equal(fixture.operationalErrors.length, 1);
  assert.equal(
    fixture.operationalErrors[0].context.operation,
    "summary_ai_consent",
  );

  // Intentional user decline clears the prior failure and stays silent.
  fixture.consentHandler = async () => "declined";
  findSummaryButton(tree).props.onPress();
  await fixture.mutations[0].lastPromise;

  tree = renderSummary();
  assert.equal(findAlerts(tree).length, 0);
  assert.equal(findSummaryButton(tree).props.label, "Generate summary");
  assert.equal(fixture.summarizeCalls.length, 0);

  // Allowing on a subsequent retry proceeds to summarizeSession.
  fixture.consentHandler = async () => "allowed";
  findSummaryButton(tree).props.onPress();
  await fixture.mutations[0].lastPromise;

  assert.equal(fixture.summarizeCalls.length, 1);
  assert.equal(fixture.summarizeCalls[0].sessionId, "session-1");
});

test("preserves existing summary failure alerts and skipped-summary notifications", async () => {
  fixture.summaryState = {
    status: "error",
    error: new Error("Check your provider API key or sign in again."),
    submittedAt: 50,
  };

  let tree = renderSummary();
  assert.equal(
    findAlerts(tree)[0].props.children,
    "Check your provider API key or sign in again.",
  );

  // Declining consent during retry leaves the existing summary error visible.
  fixture.consentHandler = async () => "declined";
  findSummaryButton(tree).props.onPress();
  await fixture.mutations[0].lastPromise;

  tree = renderSummary();
  assert.equal(
    findAlerts(tree)[0].props.children,
    "Check your provider API key or sign in again.",
  );

  // Allowing consent forwards SummarySkippedError to notifySummarySkipped.
  const skipped = new SummarySkippedError("Transcript is too short");
  fixture.consentHandler = async () => "allowed";
  fixture.summarizeHandler = async () => {
    throw skipped;
  };
  findSummaryButton(tree).props.onPress();
  await fixture.mutations[0].lastPromise;
  await Promise.resolve();

  assert.equal(fixture.skippedCalls.length, 1);
  assert.equal(fixture.skippedCalls[0].error, skipped);
});

test("audio a desktop recorded without transcription points to the desktop instead of offering Transcribe", () => {
  const render = (recordedWithoutTranscription) =>
    renderSummary({
      hasTranscript: false,
      audio: {
        data: { transcriptStatus: "processing", recordedWithoutTranscription },
        availableLocally: true,
        restore: {},
      },
    });
  const texts = (tree) =>
    findNodes(tree, (node) => node.type === "Text").map(
      (node) => node.props.children,
    );
  const transcribeButtons = (tree) =>
    findNodes(
      tree,
      (node) =>
        node.type === "Button" &&
        ["Retry transcription", "Choose transcription provider"].includes(
          node.props.label,
        ),
    );

  assert.equal(transcribeButtons(render(false)).length, 1);

  const flagged = render(true);
  assert.ok(texts(flagged).includes(DESKTOP_TRANSCRIPTION_NOTE));
  assert.equal(transcribeButtons(flagged).length, 0);
});
