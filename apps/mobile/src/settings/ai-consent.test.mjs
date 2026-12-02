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
});

const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.aiConsentFixture;
    export default {
      getItem: async (key) => f.storage.get(key) ?? null,
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@/settings/providers": `const f = globalThis.aiConsentFixture;
    export async function readProviderConfig(_accountId, kind) { return f.providers[kind]; }`,
  "./providers": `const f = globalThis.aiConsentFixture;
    export async function readProviderConfig(_accountId, kind) { return f.providers[kind]; }`,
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

beforeEach(async () => {
  fixture.providers = {
    stt: { provider: "anarlog", baseUrl: "", model: "cloud" },
    llm: { provider: "anarlog", baseUrl: "", model: "" },
  };
  await resolveAiConsentPrompt(false);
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
  await resolveAiConsentPrompt(false);
  assert.equal(await firstPrompt, false);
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
    false,
  );
  await resolveAiConsentPrompt(true);
  assert.equal(await secondPrompt, true);
  assert.equal(
    await requestAiDataSharingConsent({
      accountId: "account-a",
      kinds: ["stt", "llm"],
      entryPoint: "recording",
      hasPro: true,
    }),
    true,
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
  await resolveAiConsentPrompt(true);
  assert.equal(await switchPrompt, true);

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
  const allowed = await requestAiDataSharingConsent({
    accountId: "account-a",
    kinds: ["stt", "llm"],
    entryPoint: "recording",
    hasPro: false,
    bypass: false,
  });
  assert.equal(allowed, true);
  assert.equal(getAiConsentPrompt(), null);
});
