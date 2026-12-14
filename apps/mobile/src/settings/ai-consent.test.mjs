import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";

const sourceRoot = new URL("../", import.meta.url);
const fixture = (globalThis.aiConsentFixture = {
  storage: new Map(),
  providers: {
    stt: { provider: "anarlog", baseUrl: "", model: "cloud" },
    llm: { provider: "anarlog", baseUrl: "", model: "" },
  },
  providerError: null,
  operationalErrors: [],
});

const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.aiConsentFixture;
    export default {
      getItem: async (key) => f.storage.get(key) ?? null,
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@/settings/providers": `const f = globalThis.aiConsentFixture;
    export async function readProviderConfig(_accountId, kind) {
      if (f.providerError) throw f.providerError;
      return f.providers[kind];
    }`,
  "./providers": `const f = globalThis.aiConsentFixture;
    export async function readProviderConfig(_accountId, kind) {
      if (f.providerError) throw f.providerError;
      return f.providers[kind];
    }`,
  "react-native": `export const Platform = { OS: "ios" };`,
  "../../modules/speech-transcriber": `export default { isAvailable: () => globalThis.aiConsentFixture.onDeviceAvailable === true };`,
  "@/lib/error-reporting": `export function captureOperationalError(error, context) {
    globalThis.aiConsentFixture.operationalErrors.push({ error, context });
  }`,
};

registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/"))
      return {
        url: new URL(`${specifier.slice(2)}.ts`, sourceRoot).href,
        shortCircuit: true,
      };
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(sourceRoot.href)
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(fileURLToPath(url)))
        return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const {
  AiConsentRequiredError,
  describeAiRecipient,
  missingAiConsentRecipients,
  summarizeAiConsentStatus,
} = await import("./ai-consent-model.ts");
const {
  assertAiDataSharingConsent,
  getPrivacyPreferences,
  grantAiDataSharingConsent,
  preferencesFromStoredValue,
  revokeAiDataSharingConsent,
  setPrivacyPreference,
} = await import("./privacy-store.ts");
const {
  getAiConsentPrompt,
  requestAiDataSharingConsent,
  resolveAiConsentPrompt,
} = await import("./ai-consent.ts");
const {
  autoListenParamForDecision,
  parseAutoListenParam,
  resolveRecordingStart,
  runRecordingConsentStart,
} = await import("../note/recording-consent.ts");
const {
  beginMobileCapture,
  endMobileCapture,
  getMobileCaptureActive,
  registerMobileCapture,
  reserveMobileCapture,
  stopMobileCapture,
} = await import("../audio/capture-lifecycle.ts");

beforeEach(async () => {
  fixture.providers = {
    stt: { provider: "anarlog", baseUrl: "", model: "cloud" },
    llm: { provider: "anarlog", baseUrl: "", model: "" },
  };
  fixture.providerError = null;
  fixture.operationalErrors = [];
  await resolveAiConsentPrompt("declined");
  await revokeAiDataSharingConsent();
});

test("recipient formatting names Anarlog upstream AI providers, BYOK vendors, subscriptions, and custom hosts", () => {
  const anarlogStt = describeAiRecipient("stt", {
    provider: "anarlog",
    baseUrl: "",
  });
  assert.equal(anarlogStt.key, "stt:anarlog");
  assert.equal(anarlogStt.isAnarlogManaged, true);
  assert.match(anarlogStt.recipientSummary, /Anarlog \(Fastrepl, Inc\.\)/);
  assert.match(anarlogStt.recipientSummary, /Soniox.*Deepgram.*AssemblyAI/);

  const anarlogLlm = describeAiRecipient("llm", {
    provider: "anarlog",
    baseUrl: "",
  });
  assert.equal(anarlogLlm.key, "llm:anarlog");
  assert.equal(anarlogLlm.isAnarlogManaged, true);
  assert.match(anarlogLlm.recipientSummary, /OpenRouter/);
  assert.match(anarlogLlm.recipientSummary, /Anthropic.*OpenAI.*Google/);

  const deepgram = describeAiRecipient("stt", {
    provider: "deepgram",
    baseUrl: "https://api.deepgram.com/v1",
  });
  assert.equal(deepgram.key, "stt:deepgram");
  assert.equal(deepgram.providerName, "Deepgram");
  assert.equal(deepgram.isAnarlogManaged, false);

  const chatgpt = describeAiRecipient("llm", {
    provider: "chatgpt",
    baseUrl: "https://chatgpt.com/backend-api/codex",
  });
  assert.equal(chatgpt.key, "llm:chatgpt");
  assert.equal(chatgpt.providerName, "OpenAI (ChatGPT subscription)");

  const claude = describeAiRecipient("llm", {
    provider: "claude",
    baseUrl: "https://api.anthropic.com/v1",
  });
  assert.equal(claude.providerName, "Anthropic (Claude subscription)");

  const customA = describeAiRecipient("stt", {
    provider: "custom",
    baseUrl: "https://AI.Example.com/v1",
  });
  const customB = describeAiRecipient("stt", {
    provider: "custom",
    baseUrl: "https://other.example.com/v1",
  });
  assert.equal(customA.key, "stt:custom:ai.example.com");
  assert.equal(customA.providerName, "Custom (ai.example.com)");
  assert.notEqual(customA.key, customB.key);
});

test("privacy storage fails closed on missing, invalid, or corrupt AI consent values and preserves sibling settings", async () => {
  assert.deepEqual(preferencesFromStoredValue(null).aiConsentedRecipients, []);
  assert.deepEqual(
    preferencesFromStoredValue("{bad-json").aiConsentedRecipients,
    [],
  );
  assert.deepEqual(
    preferencesFromStoredValue(
      JSON.stringify({ aiConsentedRecipients: "stt:anarlog" }),
    ).aiConsentedRecipients,
    [],
  );
  assert.deepEqual(
    preferencesFromStoredValue(
      JSON.stringify({
        aiConsentedRecipients: [
          "llm:openai",
          "",
          42,
          "stt:anarlog",
          "llm:openai",
        ],
      }),
    ).aiConsentedRecipients,
    ["llm:openai", "stt:anarlog"],
  );

  await setPrivacyPreference("analytics", false);
  await grantAiDataSharingConsent(["stt:anarlog", "llm:anarlog"]);
  const stored = JSON.parse(fixture.storage.get("anarlog:device-privacy"));
  assert.equal(stored.analytics, false);
  assert.deepEqual(stored.aiConsentedRecipients, [
    "llm:anarlog",
    "stt:anarlog",
  ]);
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, [
    "llm:anarlog",
    "stt:anarlog",
  ]);

  await revokeAiDataSharingConsent(["llm:anarlog"]);
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, [
    "stt:anarlog",
  ]);
  await revokeAiDataSharingConsent();
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, []);
  assert.equal(
    JSON.parse(fixture.storage.get("anarlog:device-privacy")).analytics,
    false,
  );
});

test("consent prompt persists approval, re-prompts when switching providers or custom hosts, and blocks on decline or revocation", async () => {
  const firstPrompt = requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt", "llm"],
    entryPoint: "recording",
    hasPro: true,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["stt:anarlog", "llm:anarlog"],
  );

  // Declining leaves consent ungranted.
  await resolveAiConsentPrompt("declined");
  assert.equal(await firstPrompt, "declined");
  assert.equal(getAiConsentPrompt(), null);
  await assert.rejects(
    assertAiDataSharingConsent("stt", fixture.providers.stt),
    AiConsentRequiredError,
  );

  // Approving persists both active recipients and avoids re-prompting for the same setup.
  const secondPrompt = requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt", "llm"],
    entryPoint: "recording",
    hasPro: true,
  });
  await new Promise(setImmediate);
  // Concurrent duplicate request is ignored while a prompt is already open.
  assert.equal(
    await requestAiDataSharingConsent({
      accountId: "account-a",
      kinds: ["llm"],
      entryPoint: "summary",
      hasPro: true,
    }),
    "declined",
  );
  await resolveAiConsentPrompt("allowed");
  assert.equal(await secondPrompt, "allowed");
  assert.equal(
    await requestAiDataSharingConsent({
      accountId: "account-a",
      kinds: ["stt", "llm"],
      entryPoint: "recording",
      hasPro: true,
    }),
    "allowed",
  );
  assert.equal(getAiConsentPrompt(), null);

  // Switching the summary provider to Anthropic re-prompts ONLY for Anthropic.
  fixture.providers.llm = {
    provider: "anthropic",
    baseUrl: "https://api.anthropic.com/v1",
    model: "claude-sonnet-4-5",
  };
  const statusAfterSwitch = summarizeAiConsentStatus(
    getPrivacyPreferences().aiConsentedRecipients,
    [
      describeAiRecipient("stt", fixture.providers.stt),
      describeAiRecipient("llm", fixture.providers.llm),
    ],
  );
  assert.equal(statusAfterSwitch.hasAnyConsent, true);
  assert.equal(statusAfterSwitch.allActiveConsented, false);
  assert.deepEqual(
    statusAfterSwitch.missingActiveRecipients.map((item) => item.key),
    ["llm:anthropic"],
  );
  const switchPrompt = requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt", "llm"],
    entryPoint: "recording",
    hasPro: true,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["llm:anthropic"],
  );
  await resolveAiConsentPrompt("allowed");
  assert.equal(await switchPrompt, "allowed");

  // Changing custom endpoint host re-prompts for the new host.
  fixture.providers.stt = {
    provider: "custom",
    baseUrl: "https://first.example.com/v1",
    model: "whisper-1",
  };
  await grantAiDataSharingConsent(["stt:custom:first.example.com"]);
  fixture.providers.stt = {
    provider: "custom",
    baseUrl: "https://second.example.com/v1",
    model: "whisper-1",
  };
  assert.deepEqual(
    missingAiConsentRecipients(getPrivacyPreferences().aiConsentedRecipients, [
      describeAiRecipient("stt", fixture.providers.stt),
    ]).map((item) => item.key),
    ["stt:custom:second.example.com"],
  );

  // Revoking consent blocks previously approved providers again.
  await revokeAiDataSharingConsent();
  await assert.rejects(
    assertAiDataSharingConsent("llm", fixture.providers.llm),
    AiConsentRequiredError,
  );
});

test("inaccessible Anarlog Cloud providers do not prompt free Android users", async () => {
  const decision = await requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt", "llm"],
    entryPoint: "recording",
    hasPro: false,
    bypass: false,
  });
  assert.equal(decision, "allowed");
  assert.equal(getAiConsentPrompt(), null);
});

test("free accounts record locally when Anarlog Cloud is their transcription provider, and use their own provider after consent", async () => {
  assert.deepEqual(
    await resolveRecordingStart({
      mode: "prompt",
      accountId: "account-a",
      hasPro: false,
      bypass: false,
    }),
    { start: true, localOnly: true, skipAutoSummary: true },
  );
  assert.equal(getAiConsentPrompt(), null);

  fixture.providers.stt = {
    provider: "deepgram",
    baseUrl: "https://api.deepgram.com/v1",
    model: "nova-3",
  };
  const ownProvider = resolveRecordingStart({
    mode: "prompt",
    accountId: "account-a",
    hasPro: false,
    bypass: false,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["stt:deepgram"],
  );
  await resolveAiConsentPrompt("allowed");
  assert.deepEqual(await ownProvider, {
    start: true,
    localOnly: false,
    skipAutoSummary: false,
  });
});

test("on-device transcription sends nothing to an AI provider, so it never asks for consent", async () => {
  fixture.providers.stt = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
  };
  const decision = await requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt"],
    entryPoint: "recording",
    hasPro: true,
    bypass: false,
  });
  assert.equal(decision, "allowed");
  assert.equal(getAiConsentPrompt(), null);
});

test("On device recordings transcribe after Stop instead of recording locally, and summaries still ask first", async (t) => {
  fixture.onDeviceAvailable = true;
  t.after(() => {
    fixture.onDeviceAvailable = false;
  });
  assert.deepEqual(
    await resolveRecordingStart({
      mode: "prompt",
      accountId: "account-a",
      hasPro: false,
      bypass: false,
    }),
    { start: true, localOnly: false, skipAutoSummary: false },
  );
  assert.equal(getAiConsentPrompt(), null);

  fixture.providers.stt = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
  };
  const withSummaries = resolveRecordingStart({
    mode: "prompt",
    accountId: "account-a",
    hasPro: true,
    bypass: false,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["llm:anarlog"],
  );
  await resolveAiConsentPrompt("allowed");
  assert.deepEqual(await withSummaries, {
    start: true,
    localOnly: false,
    skipAutoSummary: false,
  });
});

test("changing endpoints on configurable-host providers does not inherit prior AI consent", async () => {
  const cases = [
    [
      "llm",
      "azure_openai",
      "https://org-a.openai.azure.com/openai/v1",
      "https://org-b.openai.azure.com/openai/v1",
    ],
    [
      "llm",
      "azure_ai",
      "https://a.services.ai.azure.com",
      "https://b.services.ai.azure.com",
    ],
    [
      "llm",
      "google_vertex_ai",
      "https://us-central1-aiplatform.googleapis.com/v1",
      "https://europe-west4-aiplatform.googleapis.com/v1",
    ],
    [
      "llm",
      "amazon_bedrock",
      "https://bedrock-runtime.us-east-1.amazonaws.com",
      "https://bedrock-runtime.eu-west-1.amazonaws.com",
    ],
    [
      "llm",
      "cloudflare_workers_ai",
      "https://api.cloudflare.com/client/v4/accounts/a/ai/v1",
      "https://gateway.example.com/ai/v1",
    ],
    [
      "stt",
      "azure_speech",
      "https://eastus.api.cognitive.microsoft.com",
      "https://westeurope.api.cognitive.microsoft.com",
    ],
    [
      "stt",
      "aws_transcribe",
      "https://transcribestreaming.us-east-1.amazonaws.com",
      "https://transcribestreaming.eu-west-1.amazonaws.com",
    ],
    [
      "llm",
      "openai",
      "https://api.openai.com/v1",
      "https://proxy.corp.example/v1",
    ],
  ];

  for (const [kind, provider, firstUrl, secondUrl] of cases) {
    const first = describeAiRecipient(kind, { provider, baseUrl: firstUrl });
    const second = describeAiRecipient(kind, { provider, baseUrl: secondUrl });
    assert.notEqual(
      first.key,
      second.key,
      `${kind}:${provider} should scope key to host`,
    );
    assert.match(
      second.providerName,
      new RegExp(new URL(secondUrl).host.replaceAll(".", "\\.")),
    );
    await grantAiDataSharingConsent([first.key]);
    await assert.rejects(
      assertAiDataSharingConsent(kind, { provider, baseUrl: secondUrl }),
      AiConsentRequiredError,
    );
  }
});

test("declining AI sharing allows local-only recording, keeps STT-only transcription unblocked by LLM, and releases capture reservation on error", async () => {
  // Choosing local_only on recording consent starts local-only recording without granting consent.
  const localPrompt = resolveRecordingStart({
    mode: "prompt",
    accountId: "account-a",
    hasPro: true,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["stt:anarlog", "llm:anarlog"],
  );
  await resolveAiConsentPrompt("local_only");
  assert.deepEqual(await localPrompt, {
    start: true,
    localOnly: true,
    skipAutoSummary: true,
  });
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, []);

  // Carrying local_only from Home to Note route starts local-only without re-prompting.
  assert.equal(autoListenParamForDecision("local_only"), "local");
  const carriedLocal = await resolveRecordingStart({
    mode: parseAutoListenParam("local"),
    accountId: "account-a",
    hasPro: true,
  });
  assert.deepEqual(carriedLocal, {
    start: true,
    localOnly: true,
    skipAutoSummary: true,
  });
  assert.equal(getAiConsentPrompt(), null);

  // When STT is already approved and only LLM is unapproved:
  // 1) STT-only transcription consent succeeds immediately without prompting for LLM.
  // 2) Choosing without_summaries on recording carries "stt" without granting LLM or re-prompting.
  fixture.providers.stt = {
    provider: "deepgram",
    baseUrl: "https://api.deepgram.com/v1",
    model: "nova-3",
  };
  fixture.providers.llm = {
    provider: "anthropic",
    baseUrl: "https://api.anthropic.com/v1",
    model: "claude-sonnet-4-5",
  };
  await grantAiDataSharingConsent(["stt:deepgram"]);
  assert.equal(
    await requestAiDataSharingConsent({
      accountId: "account-a",
      kinds: ["stt"],
      entryPoint: "transcription",
      hasPro: true,
    }),
    "allowed",
  );
  assert.equal(getAiConsentPrompt(), null);

  const withoutSummaryPrompt = resolveRecordingStart({
    mode: "prompt",
    accountId: "account-a",
    hasPro: true,
  });
  await new Promise(setImmediate);
  assert.deepEqual(
    getAiConsentPrompt()?.recipients.map((item) => item.key),
    ["llm:anthropic"],
  );
  await resolveAiConsentPrompt("without_summaries");
  assert.deepEqual(await withoutSummaryPrompt, {
    start: true,
    localOnly: false,
    skipAutoSummary: true,
  });
  assert.deepEqual(getPrivacyPreferences().aiConsentedRecipients, [
    "stt:deepgram",
  ]);
  assert.equal(autoListenParamForDecision("without_summaries"), "stt");
  assert.deepEqual(
    await resolveRecordingStart({
      mode: parseAutoListenParam("stt"),
      accountId: "account-a",
      hasPro: true,
    }),
    { start: true, localOnly: false, skipAutoSummary: true },
  );
  assert.equal(getAiConsentPrompt(), null);

  // Full approval propagates skipAutoSummary: false.
  await grantAiDataSharingConsent(["llm:anthropic"]);
  assert.deepEqual(
    await resolveRecordingStart({
      mode: "prompt",
      accountId: "account-a",
      hasPro: true,
    }),
    { start: true, localOnly: false, skipAutoSummary: false },
  );
  await revokeAiDataSharingConsent(["llm:anthropic"]);

  // Dismissing the consent sheet releases a shortcut capture reservation.
  const startedCalls = [];
  beginMobileCapture("shortcut-dismissed");
  const dismissedRun = runRecordingConsentStart({
    sessionId: "shortcut-dismissed",
    mode: "prompt",
    releaseCaptureIfUnstarted: true,
    accountId: "account-a",
    hasPro: true,
    isMounted: () => true,
    onStart: (opts) => startedCalls.push(opts),
  });
  await new Promise(setImmediate);
  await resolveAiConsentPrompt("declined");
  assert.equal(await dismissedRun, false);
  assert.equal(startedCalls.length, 0);
  assert.equal(getMobileCaptureActive(), false);

  // An error during consent lookup also releases the capture reservation instead of stalling shortcuts.
  beginMobileCapture("shortcut-error");
  fixture.providerError = new Error("sqlite busy");
  const failedRun = await runRecordingConsentStart({
    sessionId: "shortcut-error",
    mode: "prompt",
    releaseCaptureIfUnstarted: true,
    accountId: "account-a",
    hasPro: true,
    isMounted: () => true,
    onStart: (opts) => startedCalls.push(opts),
  });
  assert.equal(failedRun, false);
  assert.equal(startedCalls.length, 0);
  assert.equal(getMobileCaptureActive(), false);
  assert.equal(fixture.operationalErrors.length, 1);
  endMobileCapture("shortcut-error");
});

test("a manual Record on a note whose quick-action stop gave up keeps recording", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => endMobileCapture("reopened"));
  const stopped = [];
  const manualStart = (onStart) =>
    runRecordingConsentStart({
      sessionId: "reopened",
      mode: "local",
      accountId: "account-a",
      isMounted: () => true,
      onStart,
    });
  reserveMobileCapture("reopened");
  const stopping = stopMobileCapture();
  t.mock.timers.tick(60_000);
  assert.equal(await stopping, false);

  const started = await manualStart(() =>
    registerMobileCapture("reopened", async () => {
      stopped.push("reopened");
    }),
  );
  await new Promise(setImmediate);
  assert.equal(started, true);
  assert.deepEqual(stopped, []);

  // A manual start never ends a capture that is already registered.
  await manualStart(() => {});
  assert.equal(await stopMobileCapture(), true);
  assert.deepEqual(stopped, ["reopened"]);
});
