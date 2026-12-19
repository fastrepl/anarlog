import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";

import { AppLockController } from "./app-lock-model.ts";
import { languageName } from "./languages.ts";
import {
  DEFAULT_PREFERENCES,
  parsePreferences,
  normalizeDictionary,
} from "./preferences-model.ts";
import {
  defaultProviderConfig,
  providerStorageKey,
  validateProviderConfig,
  normalizeTranscriptionResponse,
  providersFor,
  isBuiltInProvider,
  isSubscriptionProvider,
} from "./providers-model.ts";

const sourceRoot = new URL("../", import.meta.url);
const providerValidationUrl = new URL(
  "../../../../packages/provider-validation/src/index.ts",
  import.meta.url,
).href;
globalThis.__DEV__ = false;
const fixture = (globalThis.mobileSettingsFixture = {
  db: null,
  keys: new Map(),
  storage: new Map(),
  sentry: { starts: 0, closes: 0, client: null, nativeEnabled: false },
  session: null,
  requests: [],
  respond: () =>
    Response.json({
      choices: [{ message: { content: "## Decisions\nShip the mobile app." } }],
    }),
});
const modules = {
  "@anlg/provider-validation": `import { verifyProviderCredentials as verifyReal } from "${providerValidationUrl}";
    export async function verifyProviderCredentials(credential, fetcher, signal) {
      const fixture = globalThis.mobileSettingsFixture;
      if (fixture.useRealProviderValidation)
        return verifyReal(credential, fetcher, signal);
      return fixture.verify(credential);
    }`,
  "@anlg/mobile-bridge": `export const ProviderTranscriptionError = Object.fromEntries(["AudioTooLarge", "AudioMissing", "ResponseTooLarge", "InvalidSettings", "TimedOut", "RequestFailed"].map(tag => [tag, {instanceOf: error => error.tag === tag}]));
  export function renderStoredTranscript(json) {
    const request = JSON.parse(json);
    const fixture = globalThis.mobileSettingsFixture;
    fixture.renderRequest = request;
    if (fixture.renderedSegments) return JSON.stringify(fixture.renderedSegments);
    const words = JSON.parse(request.words_json);
    return JSON.stringify(words.map(word => ({id: word.id, speaker: 'Speaker 1', text: word.text,
      wordCount: 1, startMs: request.started_at_ms + word.start_ms})));
  }
  export async function transcribeProviderAudio(request, options) {
    const fixture = globalThis.mobileSettingsFixture;
    fixture.nativeRequest = {request: JSON.parse(request), signal: options.signal};
    options.signal.throwIfAborted();
    if (fixture.nativeError) throw fixture.nativeError;
    return JSON.stringify({status: 200, body: JSON.stringify({results: {channels: [{alternatives: [{transcript: 'Hello', words: []}]}]}})});
  }`,
  "@/db": `const fixture = globalThis.mobileSettingsFixture;
    export async function execute(sql, params = []) { return fixture.db.prepare(sql).all(...params); }
    export async function executeTransaction(statements) {
      fixture.db.exec('BEGIN');
      try { const results = statements.map(({sql, params, expectedRowsAffected}) => {
        const changed = fixture.db.prepare(sql).run(...params).changes;
        if (expectedRowsAffected !== undefined && changed !== expectedRowsAffected)
          throw new Error("This note changed while generating its summary. Please try again.");
        return changed;
      }); fixture.db.exec('COMMIT'); return results; }
      catch (error) { fixture.db.exec('ROLLBACK'); throw error; }
    }
    export function useLiveQuery() { throw new Error('Unexpected React hook in runtime test'); }`,
  "@/auth/client": `export const supabase = { auth: { getSession: async () => ({ data: { session: globalThis.mobileSettingsFixture.session } }) } };`,
  "@/lib/env": `export const env = { apiUrl: 'https://hosted.anarlog.test', appUrl: 'https://anarlog.test', sentryDsn: 'synthetic-dsn', posthogApiKey: 'synthetic-analytics-key', posthogHost: 'https://analytics.test' };`,
  "@/lib/ids": `import { randomUUID } from 'node:crypto'; export const id = randomUUID; export const nowIso = () => new Date().toISOString();`,
  "expo-secure-store": `const fixture = globalThis.mobileSettingsFixture;
    export const WHEN_UNLOCKED_THIS_DEVICE_ONLY = 'device-only';
    export async function getItemAsync(key) { return fixture.keys.get(key)?.value ?? null; }
    export async function setItemAsync(key, value, options) { fixture.beforeKeyWrite?.(key, value); fixture.keys.set(key, {value, options}); }
    export async function deleteItemAsync(key) { fixture.keys.delete(key); }`,
  "expo/fetch": `export async function fetch(url, options) {
    const fixture = globalThis.mobileSettingsFixture;
    fixture.requests.push({url, options});
    return fixture.respond(url, options);
  }`,
  "@react-native-async-storage/async-storage": `export default {
    getItem: async key => globalThis.mobileSettingsFixture.storage.get(key) ?? null,
    setItem: async (key, value) => { globalThis.mobileSettingsFixture.storage.set(key, value); },
    removeItem: async key => { globalThis.mobileSettingsFixture.storage.delete(key); }
  };`,
  "expo-constants": `export default {expoConfig: {version: 'test'}};`,
  "../../modules/speech-transcriber": `export default { isAvailable: () => globalThis.mobileSettingsFixture.onDeviceAvailable === true };`,
  "expo-crypto": `export { randomUUID } from 'node:crypto';`,
  "react-native": `export const Platform = {OS: 'ios'}; export const AppState = { currentState: 'active', addEventListener: () => ({ remove() {} }) };`,
  "@sentry/react-native": `const state = globalThis.mobileSettingsFixture.sentry;
    export function init(options) { state.starts++; state.nativeEnabled = true; state.client = { getOptions: () => options }; }
    export function getClient() { return state.client; }
    export function withScope(callback) { callback({setTag() {}, setContext() {}, setLevel() {}}); }
    export function captureException() {}
    export async function close() { state.closes++; state.nativeEnabled = false; }
  `,
};

registerHooks({
  resolve(specifier, context, next) {
    if (modules[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(modules[specifier])}`,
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

const { setPreference, readPreferences } = await import("./preferences.ts");
const { createProviderAutosave } = await import("./provider-autosave.ts");
const {
  saveProviderConfig,
  saveProviderSetup,
  saveProviderConnection,
  readProviderConfig,
  readProviderSetup,
  readProviderStatus,
  removeProviderKey,
  resolveProvider,
} = await import("./providers.ts");
const { requestProviderTranscription } =
  await import("../data/provider-transcription.ts");
const {
  summarizeSession,
  generateSummaryAfterTranscription,
  summaryRecoveryOptions,
} = await import("../data/summarize.ts");
const { pendingSummaryStatement, PENDING_SUMMARY_PREFIX } =
  await import("../data/summary-job.ts");
const { queryClient } = await import("../lib/query-client.ts");
const { dismissToast, getToast } = await import("../lib/toast.ts");
const { loadSessionTranscripts } = await import("../data/transcripts.ts");
const { Platform } = await import("react-native");
const {
  readSubscriptionCredential,
  saveSubscriptionCredential,
  resolveSubscriptionCredential,
} = await import("./subscription-access.ts");
const { AiConsentRequiredError, aiConsentRecipientKey } =
  await import("./ai-consent-model.ts");
const { grantAiDataSharingConsent, revokeAiDataSharingConsent } =
  await import("./privacy-store.ts");

const TEST_LLM_CONSENTS = [
  ...providersFor("llm").map(({ id, baseUrl }) =>
    aiConsentRecipientKey("llm", {
      provider: id,
      baseUrl: baseUrl || "https://gateway.example/v1",
    }),
  ),
  "llm:custom:custom.test",
  "llm:azure_openai:azure.example.test",
];

function signedInWith(claims) {
  fixture.session = {
    user: { id: "account-a" },
    access_token: `synthetic.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.signature`,
  };
}

beforeEach(async () => {
  queryClient.clear();
  Platform.OS = "ios";
  fixture.nativeRequest = null;
  fixture.nativeError = null;
  fixture.renderedSegments = null;
  fixture.renderRequest = null;
  fixture.db?.close();
  fixture.db = new DatabaseSync(":memory:");
  for (const migration of [
    "20260710223922_canonical_data_model.sql",
    "20260810120000_synced_preferences.sql",
    "20260815100000_transcript_content_revision.sql",
    "20260815100100_transcript_live_deltas.sql",
  ]) {
    fixture.db.exec(
      readFileSync(
        new URL(
          `../../../../crates/db-app/migrations/${migration}`,
          import.meta.url,
        ),
        "utf8",
      ),
    );
  }
  fixture.keys.clear();
  fixture.beforeKeyWrite = null;
  fixture.session = null;
  fixture.requests = [];
  fixture.useRealProviderValidation = false;
  fixture.verify = async () => {};
  fixture.respond = () =>
    Response.json({
      choices: [{ message: { content: "## Decisions\nShip the mobile app." } }],
    });
  await revokeAiDataSharingConsent();
  await grantAiDataSharingConsent(TEST_LLM_CONSENTS);
});

test("rejected provider keys never replace working credentials or settings", async () => {
  for (const kind of ["stt", "llm"]) {
    const config = defaultProviderConfig(kind, "openai");
    await saveProviderConnection("account-a", kind, config, "working-key");
    const before = [...fixture.keys.entries()];
    fixture.verify = async () => {
      throw Error("The provider rejected this key.");
    };
    await assert.rejects(
      saveProviderConnection("account-a", kind, config, "invalid-key"),
      /rejected/,
    );
    assert.deepEqual([...fixture.keys.entries()], before);
    assert.equal(
      (await readProviderStatus("account-a", kind, "openai")).isConfigured,
      false,
    );
    fixture.verify = async () => {};
    assert.equal(
      (await readProviderStatus("account-a", kind, "openai")).isConfigured,
      true,
    );
  }
});

test("failed verification never creates a provider or exposes it in selection", async () => {
  fixture.verify = async () => {
    throw Error("Couldn’t verify this key. Check your connection.");
  };
  await assert.rejects(
    saveProviderConnection(
      null,
      "stt",
      defaultProviderConfig("stt", "deepgram"),
      "bad-key",
    ),
    /Couldn’t verify/,
  );
  assert.equal(fixture.keys.size, 0);
  assert.equal(
    (await readProviderStatus(null, "stt", "deepgram")).isConfigured,
    false,
  );
  assert.equal((await readProviderConfig(null, "stt")).provider, "anarlog");
});

test("custom STT save and availability skip model-list verification", async () => {
  fixture.useRealProviderValidation = true;
  fixture.respond = () => {
    throw Error("Custom STT verification must not request a model list.");
  };
  await saveProviderConnection(
    "account-a",
    "stt",
    { provider: "custom", baseUrl: "https://custom.test/v1" },
    "synthetic-key",
  );
  const status = await readProviderStatus("account-a", "stt", "custom");
  assert.equal(status.isConfigured, true);
  assert.equal(fixture.requests.length, 0);
});

test("provider availability follows saved device keys for transcription and summaries", async () => {
  for (const kind of ["stt", "llm"]) {
    for (const { id } of providersFor(kind)) {
      const status = await readProviderStatus("account-a", kind, id);
      assert.equal(status.isConfigured, id === "anarlog", `${kind}/${id}`);
    }
    const config = defaultProviderConfig(kind, "openai");
    await saveProviderConnection("account-a", kind, config, "synthetic-key");
    const configured = await readProviderStatus("account-a", kind, "openai");
    assert.equal(configured.isConfigured, true);
    assert.equal(configured.hasKey, true);
    assert.equal("apiKey" in configured, false);
    assert.equal(
      (await readProviderStatus("account-b", kind, "openai")).isConfigured,
      false,
    );

    await removeProviderKey("account-a", kind, "openai");
    assert.equal(
      (await readProviderStatus("account-a", kind, "openai")).isConfigured,
      false,
    );
  }
});

test("provider availability rejects invalid saved keys and incomplete custom connections", async () => {
  for (const kind of ["stt", "llm"]) {
    for (const value of ["", "  ", "bad\nkey", "x".repeat(8193)]) {
      fixture.keys.set(providerStorageKey("account-a", kind, "openai"), {
        value,
      });
      assert.equal(
        (await readProviderStatus("account-a", kind, "openai")).isConfigured,
        false,
      );
    }
    fixture.keys.set(providerStorageKey("account-a", kind, "custom"), {
      value: "synthetic-key",
    });
    assert.equal(
      (await readProviderStatus("account-a", kind, "custom")).isConfigured,
      false,
    );
    await saveProviderConnection("account-a", kind, {
      provider: "custom",
      baseUrl: "https://custom.test/v1",
    });
    assert.equal(
      (await readProviderStatus("account-a", kind, "custom")).isConfigured,
      true,
    );
  }
});

test("preference writes work offline and sync only supported preferences to the bound workspace", async () => {
  await setPreference("theme", "dark");
  assert.equal((await readPreferences()).theme, "dark");
  assert.equal(
    fixture.db.prepare("SELECT count(*) AS count FROM synced_preferences").get()
      .count,
    0,
  );
  fixture.db
    .prepare("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
    .run(
      "cloudsync_workspace_binding",
      JSON.stringify({ workspace_id: "workspace-a" }),
    );
  await setPreference("sidebar_show_tags", true);
  await setPreference("personalization_dictionary_terms", ["Anarlog", "John"]);
  assert.equal((await readPreferences()).sidebar_show_tags, true);
  assert.deepEqual((await readPreferences()).personalization_dictionary_terms, [
    "Anarlog",
    "John",
  ]);
  assert.deepEqual(
    fixture.db
      .prepare("SELECT id, workspace_id FROM synced_preferences")
      .all()
      .map((row) => ({ ...row })),
    [{ id: "sidebar_show_tags", workspace_id: "workspace-a" }],
  );
  fixture.db
    .prepare(
      "UPDATE synced_preferences SET workspace_id = ?, value_json = 'false'",
    )
    .run("workspace-b");
  assert.equal((await readPreferences()).sidebar_show_tags, true);
});

test("desktop list encoding and malformed preferences preserve usable defaults", () => {
  const preferences = parsePreferences([
    { id: "theme", value_json: '"dark"', source_rank: 0 },
    { id: "theme", value_json: '"light"', source_rank: 1 },
    {
      id: "spoken_languages",
      value_json: JSON.stringify(
        JSON.stringify(["ko", "ko", "en", "garbage!"]),
      ),
      source_rank: 0,
    },
    { id: "sidebar_show_tags", value_json: "{broken", source_rank: 0 },
  ]);
  assert.equal(preferences.theme, "light");
  assert.deepEqual(preferences.spoken_languages, ["ko", "en"]);
  assert.equal(preferences.sidebar_show_tags, false);
  assert.deepEqual(
    normalizeDictionary([
      " Anarlog ",
      "anarlog",
      "Two  words",
      "",
      "x".repeat(101),
    ]),
    ["Anarlog", "Two words"],
  );
  assert.equal(languageName("ko"), "Korean");
});

test("provider endpoints reject insecure URLs and pin credentials to known provider hosts", () => {
  for (const baseUrl of [
    "http://example.test/v1",
    "https://user:secret@example.test",
    "https://example.test?token=foo",
    "https://example.test/#hash",
  ]) {
    assert.throws(() =>
      validateProviderConfig("llm", {
        provider: "custom",
        baseUrl,
        model: "model",
      }),
    );
  }
  assert.equal(
    validateProviderConfig("llm", {
      provider: "openai",
      baseUrl: "https://wrong.test",
      model: "model",
    }).baseUrl,
    "https://api.openai.com/v1",
  );
  assert.throws(
    () =>
      validateProviderConfig("llm", {
        ...defaultProviderConfig("llm", "openai"),
        model: "",
      }),
    /model ID/,
  );
  assert.throws(() => providerStorageKey("bad.account", "stt"));
});

test("provider keys stay in device-only secure storage, separated by account and task", async () => {
  const config = {
    ...defaultProviderConfig("llm", "openai"),
    model: "test-model",
  };
  await saveProviderConfig("account-a", "llm", config, "synthetic-key-a");
  assert.equal(
    fixture.keys.get(providerStorageKey("account-a", "llm", "openai")).options
      .keychainAccessible,
    "device-only",
  );
  assert.ok(
    !JSON.stringify(
      fixture.db.prepare("SELECT * FROM app_settings").all(),
    ).includes("synthetic-key"),
  );
  assert.equal(
    fixture.db.prepare("SELECT count(*) AS count FROM synced_preferences").get()
      .count,
    0,
  );
  assert.equal(
    (await readProviderConfig("account-b", "llm")).provider,
    "anarlog",
  );
  assert.equal(
    (await readProviderConfig("account-a", "stt")).provider,
    "anarlog",
  );
  fixture.session = {
    user: { id: "account-a" },
    access_token: "synthetic-session-token",
  };
  assert.equal((await resolveProvider("llm")).apiKey, "synthetic-key-a");
  await removeProviderKey("account-a", "llm", "openai");
  await assert.rejects(resolveProvider("llm"), /Add an API key/);
  assert.equal(fixture.requests.length, 0);
});

test("hosted Anarlog Pro requires a session token", async () => {
  fixture.session = null;
  await assert.rejects(resolveProvider("stt"), /Sign in to use Anarlog Pro/);
});

function chatgptCredential(overrides = {}) {
  const payload = {
    "https://api.openai.com/auth": {
      chatgpt_account_id: "chatgpt-workspace",
      chatgpt_compute_residency: "us",
    },
  };
  return {
    type: "oauth",
    access: `test.${Buffer.from(JSON.stringify(payload)).toString("base64url")}.signature`,
    refresh: "synthetic-chatgpt-refresh",
    accountId: "chatgpt-workspace",
    expires: Date.now() + 3600_000,
    ...overrides,
  };
}

test("ChatGPT device credentials discover models and generate a persisted summary without Anarlog Pro", async () => {
  signedInWith({ entitlements: [] });
  createNote();
  const credential = chatgptCredential();
  await saveSubscriptionCredential("account-a", "chatgpt", credential);
  const config = {
    ...defaultProviderConfig("llm", "chatgpt"),
    model: "test-chat",
  };
  await saveProviderConfig("account-a", "llm", config);
  fixture.verify = () => {
    throw new Error("Subscription tokens must not be verified as API keys");
  };
  fixture.respond = (url, options) => {
    assert.equal(options.headers.Authorization, `Bearer ${credential.access}`);
    assert.equal(options.headers["ChatGPT-Account-ID"], "chatgpt-workspace");
    assert.equal(options.headers["x-openai-internal-codex-residency"], "us");
    if (url.includes("/models?"))
      return Response.json({
        models: [
          { slug: "test-chat" },
          { slug: "hidden-model", visibility: "hide" },
        ],
      });
    assert.equal(url, "https://chatgpt.com/backend-api/codex/responses");
    const body = JSON.parse(options.body);
    assert.equal(body.model, "test-chat");
    assert.equal(body.store, false);
    assert.equal(body.stream, true);
    assert.ok(body.instructions.includes("Summarize"));
    assert.ok(body.input[0].content[0].text.includes("Ship the app"));
    assert.ok(!("max_output_tokens" in body));
    return new Response(
      `data: ${JSON.stringify({ type: "response.completed", response: { status: "completed", output: [{ type: "message", content: [{ type: "output_text", text: "## Decisions\nShip the mobile app." }] }] } })}\n\n`,
      { headers: { "Content-Type": "text/event-stream" } },
    );
  };
  assert.equal(
    (await readProviderStatus("account-a", "llm", "chatgpt")).isConfigured,
    true,
  );
  assert.deepEqual(
    await discoverProviderModels(
      "account-a",
      config,
      new AbortController().signal,
    ),
    ["test-chat"],
  );
  await summarizeSession("note-1");
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE kind = 'summary'")
      .get().body,
    "## Decisions\nShip the mobile app.",
  );
  assert.ok(
    !JSON.stringify(
      fixture.db.prepare("SELECT * FROM app_settings").all(),
    ).includes(credential.access),
  );
  assert.ok(
    !JSON.stringify(
      fixture.db.prepare("SELECT * FROM session_documents").all(),
    ).includes(credential.refresh),
  );
  await assert.rejects(
    resolveSubscriptionCredential("account-b", "chatgpt"),
    /Connect ChatGPT/,
  );
});

test("other subscription providers isolate credentials and persist summaries through their own authenticated endpoints", async () => {
  for (const provider of ["claude", "grok", "github_copilot", "kimi_code"]) {
    fixture.db.exec(
      "DELETE FROM app_settings; DELETE FROM session_documents; DELETE FROM sessions",
    );
    signedInWith({ entitlements: [] });
    createNote();
    const credential = {
      type: "oauth",
      access: `${provider}-access`,
      refresh: `${provider}-refresh`,
      expires: Date.now() + 3600_000,
    };
    const config = {
      ...defaultProviderConfig("llm", provider),
      model: "test-chat",
    };
    if (provider !== "kimi_code")
      await saveSubscriptionCredential("account-a", provider, credential);
    fixture.verify = async (value) => {
      assert.equal(value.provider, "kimi_code");
      assert.equal(value.apiKey, "kimi-key");
    };
    await saveProviderConfig(
      "account-a",
      "llm",
      config,
      provider === "kimi_code" ? "kimi-key" : undefined,
    );
    fixture.respond = (url, options) => {
      assert.equal(
        options.headers.Authorization,
        `Bearer ${provider === "kimi_code" ? "kimi-key" : credential.access}`,
      );
      if (url.endsWith("/models"))
        return Response.json({
          data: [
            { id: "test-chat" },
            ...(provider === "github_copilot"
              ? [{ id: "hidden-model", model_picker_enabled: false }]
              : []),
          ],
        });
      const body = JSON.parse(options.body);
      assert.equal(body.model, "test-chat");
      if (provider === "claude") {
        assert.equal(url, "https://api.anthropic.com/v1/messages");
        assert.ok(!("x-api-key" in options.headers));
        assert.ok(options.headers["anthropic-beta"].includes("oauth"));
        assert.equal(
          body.system[0].text,
          "You are Claude Code, Anthropic's official CLI for Claude.",
        );
        assert.ok(body.messages[0].content.includes("Ship the app"));
        return Response.json({
          content: [
            { type: "thinking", text: "reasoning" },
            { type: "text", text: "## Decisions\nShip the mobile app." },
          ],
        });
      }
      assert.equal(url, `${config.baseUrl}/chat/completions`);
      if (provider === "github_copilot")
        assert.equal(options.headers["Copilot-Integration-Id"], "vscode-chat");
      assert.ok(body.messages[1].content.includes("Ship the app"));
      return Response.json({
        choices: [
          { message: { content: "## Decisions\nShip the mobile app." } },
        ],
      });
    };
    assert.equal(
      (await readProviderStatus("account-a", "llm", provider)).isConfigured,
      true,
    );
    assert.deepEqual(
      await discoverProviderModels(
        "account-a",
        config,
        new AbortController().signal,
      ),
      ["test-chat"],
    );
    await summarizeSession("note-1");
    assert.equal(
      fixture.db
        .prepare("SELECT body FROM session_documents WHERE kind = 'summary'")
        .get().body,
      "## Decisions\nShip the mobile app.",
    );
    const persisted = JSON.stringify(
      fixture.db.prepare("SELECT * FROM app_settings").all(),
    );
    assert.ok(
      !persisted.includes(credential.access) &&
        !persisted.includes(credential.refresh) &&
        !persisted.includes("kimi-key"),
    );
    if (provider !== "kimi_code") {
      await assert.rejects(
        resolveSubscriptionCredential("account-b", provider),
        /Connect/,
      );
      assert.equal(
        await readSubscriptionCredential("account-a", "chatgpt"),
        null,
      );
    }
    await removeProviderKey("account-a", "llm", provider);
    assert.equal(
      (await readProviderStatus("account-a", "llm", provider)).hasKey,
      false,
    );
  }
});

test("concurrent ChatGPT requests persist rotated tokens and disconnect cannot be undone by a late refresh", async () => {
  const expired = chatgptCredential({ expires: 0 });
  await saveSubscriptionCredential("account-a", "chatgpt", expired);
  const next = chatgptCredential({
    refresh: "rotated-refresh",
    access: "rotated-access",
  });
  let refreshed = false;
  fixture.respond = (url, options) => {
    assert.equal(url, "https://auth.openai.com/oauth/token");
    assert.equal(
      new URLSearchParams(options.body).get("refresh_token"),
      expired.refresh,
    );
    assert.equal(
      refreshed,
      false,
      "a second request must reuse the newly persisted credential",
    );
    refreshed = true;
    return Response.json({
      access_token: next.access,
      refresh_token: next.refresh,
      expires_in: 3600,
    });
  };
  const results = await Promise.all([
    resolveSubscriptionCredential("account-a", "chatgpt"),
    resolveSubscriptionCredential("account-a", "chatgpt"),
  ]);
  assert.equal(results[0].access, next.access);
  assert.equal(results[1].refresh, next.refresh);
  assert.equal(
    (await readSubscriptionCredential("account-a", "chatgpt")).refresh,
    next.refresh,
  );
  await saveSubscriptionCredential("account-a", "chatgpt", expired);
  let finish;
  let started;
  const requestStarted = new Promise((resolve) => {
    started = resolve;
  });
  fixture.respond = () => {
    started();
    return new Promise((resolve) => {
      finish = resolve;
    });
  };
  const refreshing = resolveSubscriptionCredential("account-a", "chatgpt");
  await requestStarted;
  const disconnecting = removeProviderKey("account-a", "llm", "chatgpt");
  finish(
    Response.json({
      access_token: next.access,
      refresh_token: next.refresh,
      expires_in: 3600,
    }),
  );
  await Promise.all([refreshing, disconnecting]);
  assert.equal(await readSubscriptionCredential("account-a", "chatgpt"), null);
  await assert.rejects(
    resolveSubscriptionCredential("account-a", "chatgpt"),
    /Connect ChatGPT/,
  );
  assert.equal(fixture.keys.size, 0);
});

test("large ChatGPT credentials survive keychain limits and failed replacement keeps the previous connection", async () => {
  fixture.beforeKeyWrite = (_key, value) => {
    if (Buffer.byteLength(value) > 2048)
      throw new Error("Keychain value too large");
  };
  const original = chatgptCredential({ access: "a".repeat(6000) });
  await saveSubscriptionCredential("account-a", "chatgpt", original);
  assert.deepEqual(
    await readSubscriptionCredential("account-a", "chatgpt"),
    original,
  );
  const before = [...fixture.keys.entries()];
  fixture.beforeKeyWrite = () => {
    throw new Error("Keychain unavailable");
  };
  await assert.rejects(
    saveSubscriptionCredential("account-a", "chatgpt", chatgptCredential()),
    /Keychain unavailable/,
  );
  assert.deepEqual(
    await readSubscriptionCredential("account-a", "chatgpt"),
    original,
  );
  assert.deepEqual([...fixture.keys.entries()], before);
  const cancelled = new AbortController();
  cancelled.abort();
  await assert.rejects(
    saveSubscriptionCredential(
      "account-a",
      "chatgpt",
      chatgptCredential(),
      cancelled.signal,
    ),
    { name: "AbortError" },
  );
  assert.deepEqual(
    await readSubscriptionCredential("account-a", "chatgpt"),
    original,
  );
});

test("saving provider credentials leaves the active selection unchanged", async () => {
  const config = {
    ...defaultProviderConfig("llm", "openai"),
    model: "saved-openai-model",
  };
  await saveProviderSetup("account-a", "llm", config, "synthetic-key");
  assert.equal(
    (await readProviderConfig("account-a", "llm")).provider,
    "anarlog",
  );
  assert.deepEqual(
    await readProviderSetup("account-a", "llm", "openai"),
    config,
  );
  assert.equal(
    fixture.keys.get(providerStorageKey("account-a", "llm", "openai")).value,
    "synthetic-key",
  );
  assert.equal(
    (await readProviderSetup("account-b", "llm", "openai")).model,
    "",
  );
  assert.equal(
    (await readProviderConfig("account-a", "stt")).provider,
    "anarlog",
  );
  assert.equal(fixture.requests.length, 0);
});

test("credentials can be saved before choosing a summary model", async () => {
  const connection = defaultProviderConfig("llm", "openai");
  await saveProviderConnection("account-a", "llm", connection, "synthetic-key");
  assert.equal(
    (await readProviderSetup("account-a", "llm", "openai")).model,
    "",
  );
  assert.equal(
    (await readProviderConfig("account-a", "llm")).provider,
    "anarlog",
  );
  assert.equal(
    fixture.keys.get(providerStorageKey("account-a", "llm", "openai")).value,
    "synthetic-key",
  );
  await assert.rejects(
    saveProviderConfig("account-a", "llm", connection),
    /model ID/,
  );

  await saveProviderConfig("account-a", "llm", {
    ...connection,
    model: "chosen-model",
  });
  signedInWith({});
  assert.equal((await resolveProvider("llm")).model, "chosen-model");
  assert.equal(fixture.requests.length, 0);
});

test("credential edits preserve the latest model instead of restoring a stale form value", async () => {
  const earlier = {
    ...defaultProviderConfig("llm", "custom"),
    baseUrl: "https://old.test/v1",
    model: "first-model",
  };
  await saveProviderConfig("account-a", "llm", earlier, "synthetic-old-key");
  await saveProviderConfig("account-a", "llm", {
    ...earlier,
    model: "new-model",
  });
  await saveProviderConnection(
    "account-a",
    "llm",
    { ...earlier, baseUrl: "https://new.test/v1" },
    "synthetic-new-key",
  );
  const active = await readProviderConfig("account-a", "llm");
  assert.equal(active.model, "new-model");
  assert.equal(active.baseUrl, "https://new.test/v1");
});

test("saving another provider's connection cannot change the active model", async () => {
  const active = {
    ...defaultProviderConfig("llm", "openai"),
    model: "active-model",
  };
  await saveProviderConfig("account-a", "llm", active, "synthetic-openai-key");
  await saveProviderConnection(
    "account-a",
    "llm",
    defaultProviderConfig("llm", "anthropic"),
    "synthetic-anthropic-key",
  );
  assert.deepEqual(await readProviderConfig("account-a", "llm"), active);
  assert.equal(
    (await readProviderSetup("account-a", "llm", "anthropic")).model,
    "",
  );
});

test("connection autosave accepts credentials without a model and rejects incomplete connections", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const writes = [];
  const autosave = createProviderAutosave(
    "llm",
    (draft) =>
      writes.push(
        saveProviderConnection("account-a", "llm", draft.config, draft.apiKey),
      ),
    { connectionOnly: true },
  );
  const config = {
    ...defaultProviderConfig("llm", "custom"),
    baseUrl: "https://custom.test/v1",
  };
  autosave.schedule(config, "synthetic-key", false);
  t.mock.timers.tick(500);
  await Promise.all(writes);
  assert.equal(writes.length, 1);
  assert.equal(
    (await readProviderSetup("account-a", "llm", "custom")).model,
    "",
  );
  for (const baseUrl of [
    "",
    "http://custom.test",
    "https://user:secret@custom.test",
  ]) {
    autosave.schedule({ ...config, baseUrl }, "synthetic-key", true);
    autosave.flush();
  }
  assert.equal(writes.length, 1);
});

test("switching providers restores each saved model and endpoint without re-entering keys", async () => {
  const openai = {
    ...defaultProviderConfig("llm", "openai"),
    model: "openai-model",
  };
  const custom = {
    provider: "custom",
    baseUrl: "https://private-provider.test/v1",
    model: "custom-model",
  };
  await saveProviderSetup("account-a", "llm", openai, "synthetic-openai-key");
  await saveProviderSetup("account-a", "llm", custom, "synthetic-custom-key");
  for (const config of [openai, custom, openai]) {
    await saveProviderConfig(
      "account-a",
      "llm",
      await readProviderSetup("account-a", "llm", config.provider),
    );
    assert.deepEqual(await readProviderConfig("account-a", "llm"), config);
  }
  assert.equal(fixture.keys.size, 2);
});

test("editing an active provider updates its runtime config while editing another does not", async () => {
  const active = {
    ...defaultProviderConfig("llm", "openai"),
    model: "first-model",
  };
  await saveProviderConfig("account-a", "llm", active, "synthetic-openai-key");
  const updated = { ...active, model: "updated-model" };
  await saveProviderSetup("account-a", "llm", updated);
  await saveProviderSetup(
    "account-a",
    "llm",
    { ...defaultProviderConfig("llm", "anthropic"), model: "anthropic-model" },
    "synthetic-anthropic-key",
  );
  assert.deepEqual(await readProviderConfig("account-a", "llm"), updated);
  signedInWith({});
  assert.equal((await resolveProvider("llm")).model, "updated-model");
});

test("legacy active settings survive the first provider switch, including edits made by older builds", async () => {
  const legacy = {
    ...defaultProviderConfig("stt", "deepgram"),
    model: "legacy-model",
  };
  const activeId = providerStorageKey("account-a", "stt");
  fixture.db
    .prepare("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
    .run(activeId, JSON.stringify(legacy));
  fixture.db
    .prepare("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
    .run(
      providerStorageKey("account-a", "stt", "deepgram"),
      JSON.stringify({ ...legacy, model: "outdated-model" }),
    );
  fixture.keys.set(providerStorageKey("account-a", "stt", "deepgram"), {
    value: "synthetic-existing-key",
  });
  assert.deepEqual(
    await readProviderSetup("account-a", "stt", "deepgram"),
    legacy,
  );
  await saveProviderConfig("account-a", "stt", defaultProviderConfig("stt"));
  const restored = await readProviderSetup("account-a", "stt", "deepgram");
  assert.deepEqual(restored, legacy);
  await saveProviderConfig("account-a", "stt", restored);
  assert.deepEqual(await readProviderConfig("account-a", "stt"), legacy);
});

test("invalid setup or a removed key cannot replace the current provider", async () => {
  const config = defaultProviderConfig("stt", "deepgram");
  await assert.rejects(
    saveProviderSetup("account-a", "stt", config),
    /Enter an API key/,
  );
  assert.equal(
    fixture.db
      .prepare(
        "SELECT count(*) AS count FROM app_settings WHERE id LIKE 'anarlog.provider.%'",
      )
      .get().count,
    0,
  );
  await saveProviderSetup("account-a", "stt", config, "synthetic-key");
  await removeProviderKey("account-a", "stt", "deepgram");
  await assert.rejects(
    saveProviderConfig("account-a", "stt", config),
    /Enter an API key/,
  );
  assert.equal(
    (await readProviderConfig("account-a", "stt")).provider,
    "anarlog",
  );
  assert.deepEqual(
    await readProviderSetup("account-a", "stt", "deepgram"),
    config,
  );
});

test("provider autosave waits for typing to stop and persists only the latest valid draft", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const writes = [];
  const autosave = createProviderAutosave("llm", (draft) => {
    writes.push(
      saveProviderSetup("account-a", "llm", draft.config, draft.apiKey),
    );
  });
  const config = {
    ...defaultProviderConfig("llm", "openai"),
    model: "first-model",
  };
  autosave.schedule(config, "synthetic-first-key", false);
  t.mock.timers.tick(300);
  const latest = { ...config, model: "latest-model" };
  autosave.schedule(latest, "synthetic-latest-key", false);
  t.mock.timers.tick(499);
  assert.equal(writes.length, 0);
  t.mock.timers.tick(1);
  await Promise.all(writes);
  assert.equal(writes.length, 1);
  assert.deepEqual(
    await readProviderSetup("account-a", "llm", "openai"),
    latest,
  );
  assert.equal(
    fixture.keys.get(providerStorageKey("account-a", "llm", "openai")).value,
    "synthetic-latest-key",
  );
  assert.equal(
    (await readProviderConfig("account-a", "llm")).provider,
    "anarlog",
  );
});

test("an incomplete or invalid edit cancels the pending provider autosave", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const writes = [];
  const autosave = createProviderAutosave("llm", (draft) => writes.push(draft));
  const config = {
    provider: "custom",
    baseUrl: "https://provider.test/v1",
    model: "custom-model",
  };
  for (const [draft, key] of [
    [{ ...config, model: "" }, "synthetic-key"],
    [{ ...config, model: "line\nbreak" }, "synthetic-key"],
    [{ ...config, baseUrl: "http://provider.test/v1" }, "synthetic-key"],
    [
      { ...config, baseUrl: "https://user:password@provider.test" },
      "synthetic-key",
    ],
    [config, ""],
    [config, "line\nbreak"],
    [config, "a".repeat(8193)],
  ]) {
    autosave.schedule(config, "synthetic-valid-key", false);
    autosave.schedule(draft, key, false);
    autosave.flush();
    t.mock.timers.tick(500);
    assert.equal(writes.length, 0);
  }
});

test("autosave flushes on leaving a field exactly once and reuses a saved key", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const config = defaultProviderConfig("stt", "deepgram");
  await saveProviderConfig(
    "account-a",
    "stt",
    config,
    "synthetic-existing-key",
  );
  const writes = [];
  const autosave = createProviderAutosave("stt", (draft) => {
    writes.push(
      saveProviderSetup("account-a", "stt", draft.config, draft.apiKey),
    );
  });
  const edited = { ...config, model: "  edited-model  " };
  autosave.schedule(edited, "", true);
  autosave.flush();
  autosave.flush();
  t.mock.timers.tick(500);
  await Promise.all(writes);
  assert.equal(writes.length, 1);
  assert.equal(
    (await readProviderConfig("account-a", "stt")).model,
    "edited-model",
  );
  assert.equal(
    fixture.keys.get(providerStorageKey("account-a", "stt", "deepgram")).value,
    "synthetic-existing-key",
  );
});

test("canceling a pending autosave does not restore a removed provider key", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const config = defaultProviderConfig("stt", "deepgram");
  await saveProviderSetup("account-a", "stt", config, "synthetic-existing-key");
  const writes = [];
  const autosave = createProviderAutosave("stt", (draft) => writes.push(draft));
  autosave.schedule(config, "synthetic-replacement-key", true);
  autosave.cancel();
  await removeProviderKey("account-a", "stt", "deepgram");
  autosave.flush();
  t.mock.timers.tick(500);
  assert.equal(writes.length, 0);
  assert.equal(fixture.keys.size, 0);
  assert.deepEqual(
    await readProviderSetup("account-a", "stt", "deepgram"),
    config,
  );
});

test("invalid autosaved edits preserve the last working provider configuration", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const config = defaultProviderConfig("stt", "deepgram");
  await saveProviderConfig(
    "account-a",
    "stt",
    config,
    "synthetic-existing-key",
  );
  const writes = [];
  const autosave = createProviderAutosave("stt", (draft) => {
    writes.push(
      saveProviderSetup("account-a", "stt", draft.config, draft.apiKey),
    );
  });
  autosave.schedule({ ...config, model: "" }, "", true);
  t.mock.timers.tick(500);
  assert.equal(writes.length, 0);
  assert.deepEqual(await readProviderConfig("account-a", "stt"), config);
  assert.equal(fixture.requests.length, 0);
});

test("corrupt privacy JSON does not enable app lock", async () => {
  const { preferencesFromStoredValue } = await import("./privacy-store.ts");
  assert.deepEqual(preferencesFromStoredValue("{not-json"), {
    analytics: false,
    errorReports: false,
    appLock: false,
    aiConsentedRecipients: [],
  });
  assert.equal(preferencesFromStoredValue(null).analytics, true);
  assert.equal(preferencesFromStoredValue('{"appLock":true}').appLock, true);
});

test("missing keys cannot activate a provider and selecting Pro uses only the account token", async () => {
  await assert.rejects(
    saveProviderConfig(null, "stt", defaultProviderConfig("stt", "openai")),
    /Enter an API key/,
  );
  assert.equal((await readProviderConfig(null, "stt")).provider, "anarlog");
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  assert.equal(
    (await resolveProvider("stt")).apiKey,
    fixture.session.access_token,
  );
});

test("active trials use hosted models; expired trials cannot send STT or summary requests", async () => {
  createNote();
  const trial = {
    subscription_status: "trialing",
    trial_end: Date.now() / 1000 + 21 * 86400,
    entitlements: ["hyprnote_pro"],
  };
  signedInWith(trial);
  assert.equal(
    (await resolveProvider("stt")).apiKey,
    fixture.session.access_token,
  );
  await summarizeSession("note-1");
  assert.equal(
    fixture.requests[0].url,
    "https://hosted.anarlog.test/llm/chat/completions",
  );
  fixture.requests = [];
  signedInWith({ ...trial, trial_end: Date.now() / 1000 - 1 });
  await assert.rejects(
    resolveProvider("stt"),
    /active Pro trial or subscription/,
  );
  await assert.rejects(
    summarizeSession("note-1"),
    /active Pro trial or subscription/,
  );
  assert.equal(fixture.requests.length, 0);
  assert.match(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
      .get().body,
    /Ship the app/,
  );
  assert.equal(
    fixture.db
      .prepare(
        "SELECT count(*) AS count FROM session_documents WHERE kind = 'summary'",
      )
      .get().count,
    1,
  );
});

test("usage analytics off tells the hosted LLM proxy to skip analytics and never marks BYOK requests", async (t) => {
  const { setPrivacyPreference } = await import("./privacy-store.ts");
  t.after(() => setPrivacyPreference("analytics", true));
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const lastRequest = () => fixture.requests.at(-1);

  await setPrivacyPreference("analytics", false);
  await summarizeSession("note-1");
  assert.equal(
    lastRequest().url,
    "https://hosted.anarlog.test/llm/chat/completions",
  );
  assert.equal(lastRequest().options.headers["x-anarlog-usage-data"], "off");

  await setPrivacyPreference("analytics", true);
  await summarizeSession("note-1");
  assert.equal(
    lastRequest().url,
    "https://hosted.anarlog.test/llm/chat/completions",
  );
  assert.equal(
    lastRequest().options.headers["x-anarlog-usage-data"],
    undefined,
  );

  await setPrivacyPreference("analytics", false);
  await saveProviderConfig(
    "account-a",
    "llm",
    { ...defaultProviderConfig("llm", "openai"), model: "test-model" },
    "synthetic-llm-key",
  );
  await summarizeSession("note-1");
  assert.equal(lastRequest().url, "https://api.openai.com/v1/chat/completions");
  assert.equal(
    lastRequest().options.headers["x-anarlog-usage-data"],
    undefined,
  );
});

test("accounts without Pro transcribe on a capable iPhone for free; Pro keeps Anarlog unless it picks On device", async (t) => {
  t.after(() => {
    fixture.onDeviceAvailable = false;
  });
  const onDevice = {
    provider: "apple_speech",
    baseUrl: "",
    model: "apple-speech",
    apiKey: "",
  };
  const expired = {
    subscription_status: "trialing",
    trial_end: Date.now() / 1000 - 1,
    entitlements: ["hyprnote_pro"],
  };
  signedInWith(expired);
  await assert.rejects(
    resolveProvider("stt"),
    /active Pro trial or subscription/,
  );

  fixture.onDeviceAvailable = true;
  assert.deepEqual(await resolveProvider("stt"), onDevice);
  await assert.rejects(
    resolveProvider("llm"),
    /active Pro trial or subscription/,
  );
  Platform.OS = "android";
  await assert.rejects(
    resolveProvider("stt"),
    /active Pro trial or subscription/,
  );
  Platform.OS = "ios";

  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  assert.equal((await resolveProvider("stt")).provider, "anarlog");
  await saveProviderConfig(
    "account-a",
    "stt",
    defaultProviderConfig("stt", "apple_speech"),
  );
  assert.deepEqual(await resolveProvider("stt"), onDevice);
  assert.equal(fixture.keys.size, 0);
  assert.equal(fixture.requests.length, 0);

  signedInWith(expired);
  assert.deepEqual(await resolveProvider("stt"), onDevice);
  fixture.onDeviceAvailable = false;
  await assert.rejects(resolveProvider("stt"), {
    code: "on_device_unavailable",
  });
});

test("expired trial users can keep using their own transcription and summary keys", async () => {
  createNote();
  signedInWith({
    subscription_status: "paused",
    entitlements: ["hyprnote_pro"],
  });
  await saveProviderConfig(
    "account-a",
    "stt",
    { ...defaultProviderConfig("stt", "openai"), model: "whisper-1" },
    "synthetic-stt-key",
  );
  await saveProviderConfig(
    "account-a",
    "llm",
    { ...defaultProviderConfig("llm", "openai"), model: "test-model" },
    "synthetic-llm-key",
  );
  assert.equal((await resolveProvider("stt")).apiKey, "synthetic-stt-key");
  await summarizeSession("note-1");
  assert.equal(
    fixture.requests[0].url,
    "https://api.openai.com/v1/chat/completions",
  );
  assert.equal(
    fixture.requests[0].options.headers.Authorization,
    "Bearer synthetic-llm-key",
  );
});

test("OpenAI-compatible audio goes directly to the chosen host as multipart, with language and dictionary", async () => {
  Platform.OS = "web";
  fixture.respond = () => Response.json({ text: "Hello Anarlog" });
  const audio = new File(["synthetic audio"], "audio.wav", {
    type: "audio/wav",
  });
  const response = await requestProviderTranscription(
    audio,
    "audio/wav",
    {
      ...defaultProviderConfig("stt", "openai"),
      apiKey: "synthetic-provider-key",
    },
    {
      ...DEFAULT_PREFERENCES,
      ai_language: "ko-KR",
      personalization_dictionary_terms: ["Anarlog"],
    },
    new AbortController().signal,
  );
  const { url, options } = fixture.requests[0];
  assert.equal(url, "https://api.openai.com/v1/audio/transcriptions");
  assert.equal(options.headers.Authorization, "Bearer synthetic-provider-key");
  assert.equal(options.redirect, "error");
  assert.equal(options.body.get("language"), "ko");
  assert.equal(options.body.get("prompt"), "Anarlog");
  assert.equal(options.body.get("file").name, "audio.wav");
  assert.equal(
    normalizeTranscriptionResponse("openai", JSON.parse(response.body)).results
      .channels[0].alternatives[0].transcript,
    "Hello Anarlog",
  );
});

test("Deepgram receives raw audio with its auth scheme and vocabulary options", async () => {
  Platform.OS = "web";
  fixture.respond = () => Response.json({ results: { channels: [] } });
  const audio = new File(["audio"], "audio.wav");
  await requestProviderTranscription(
    audio,
    "audio/wav",
    {
      ...defaultProviderConfig("stt", "deepgram"),
      apiKey: "synthetic-deepgram-key",
    },
    { ...DEFAULT_PREFERENCES, personalization_dictionary_terms: ["Anarlog"] },
    new AbortController().signal,
  );
  const { url, options } = fixture.requests[0];
  assert.equal(new URL(url).origin, "https://api.deepgram.com");
  assert.equal(new URL(url).searchParams.get("keyterm"), "Anarlog");
  assert.equal(options.headers.Authorization, "Token synthetic-deepgram-key");
  assert.equal(options.body, audio);
});

test("oversized provider audio is rejected before sending a request", async () => {
  Platform.OS = "web";
  await assert.rejects(
    requestProviderTranscription(
      { size: 26 * 1024 * 1024 },
      "audio/wav",
      { ...defaultProviderConfig("stt", "openai"), apiKey: "synthetic" },
      DEFAULT_PREFERENCES,
      new AbortController().signal,
    ),
    /25 MB/,
  );
  assert.equal(fixture.requests.length, 0);
});

function createNote() {
  fixture.db
    .prepare(
      "INSERT INTO sessions (id, workspace_id, title) VALUES ('note-1', 'workspace-a', 'Planning')",
    )
    .run();
  fixture.db
    .prepare(
      "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('note-1', 'note-1', 'note', 'markdown', '# Planning\n\nShip the app next week.')",
    )
    .run();
}

test("summary generation uses the selected provider and persists a canonical summary without changing notes", async () => {
  createNote();
  await setPreference("ai_language", "ko");
  await saveProviderConfig(
    null,
    "llm",
    { ...defaultProviderConfig("llm", "anthropic"), model: "test-model" },
    "synthetic-anthropic-key",
  );
  fixture.respond = () =>
    Response.json({
      content: [{ type: "text", text: "## Decisions\nShip it." }],
    });
  await summarizeSession("note-1");
  const { url, options } = fixture.requests[0];
  assert.equal(url, "https://api.anthropic.com/v1/messages");
  assert.equal(options.headers["x-api-key"], "synthetic-anthropic-key");
  const request = JSON.parse(options.body);
  assert.match(request.system, /in ko/);
  assert.match(request.system, /detailed account/);
  const summary = fixture.db
    .prepare("SELECT * FROM session_documents WHERE kind = 'summary'")
    .get();
  assert.equal(summary.id, "summary:note-1");
  assert.equal(summary.workspace_id, "workspace-a");
  assert.equal(summary.body_format, "markdown");
  assert.equal(
    JSON.parse(summary.generation_metadata_json).provider,
    "anthropic",
  );
  assert.match(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
      .get().body,
    /Ship the app next week/,
  );
  fixture.db
    .prepare(
      "UPDATE session_documents SET deleted_at = 'deleted', updated_at = 'deleted' WHERE id = ?",
    )
    .run(summary.id);
  await summarizeSession("note-1");
  assert.equal(
    fixture.db
      .prepare(
        "SELECT count(*) AS count FROM session_documents WHERE kind = 'summary' AND deleted_at IS NULL",
      )
      .get().count,
    1,
  );
  assert.equal(
    fixture.db
      .prepare(
        "SELECT id FROM session_documents WHERE kind = 'summary' AND deleted_at IS NULL",
      )
      .get().id,
    summary.id,
  );
});

test("a concurrent summary edit is preserved when a generation finishes", async () => {
  createNote();
  await saveProviderConfig(
    null,
    "llm",
    { ...defaultProviderConfig("llm", "openai"), model: "test-model" },
    "synthetic-key",
  );
  fixture.db
    .prepare(
      "INSERT INTO session_documents (id, session_id, kind, body, updated_at) VALUES ('summary-1', 'note-1', 'summary', 'Original', 'before')",
    )
    .run();
  fixture.respond = () => {
    fixture.db
      .prepare(
        "UPDATE session_documents SET body = 'Edited on desktop', updated_at = 'after' WHERE id = 'summary-1'",
      )
      .run();
    return Response.json({ choices: [{ message: { content: "Generated" } }] });
  };
  await assert.rejects(summarizeSession("note-1"), /note changed/);
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'summary-1'")
      .get().body,
    "Edited on desktop",
  );
});

test("summary provider errors cannot overwrite an existing summary or expose the response body", async () => {
  createNote();
  await saveProviderConfig(
    null,
    "llm",
    { ...defaultProviderConfig("llm", "openai"), model: "test-model" },
    "synthetic-key",
  );
  fixture.respond = () =>
    new Response("sensitive provider response", { status: 401 });
  await assert.rejects(
    summarizeSession("note-1"),
    (error) =>
      /Check your provider/.test(error.message) &&
      !error.message.includes("sensitive"),
  );
  assert.equal(
    fixture.db
      .prepare(
        "SELECT count(*) AS count FROM session_documents WHERE kind = 'summary'",
      )
      .get().count,
    0,
  );
});

test("app lock covers inactive snapshots and requires authentication after backgrounding", () => {
  const lock = new AppLockController();
  lock.beginAuthentication();
  lock.appStateChanged("inactive");
  lock.appStateChanged("active");
  lock.finishAuthentication(true);
  assert.equal(lock.getSnapshot().locked, false);
  lock.appStateChanged("inactive");
  assert.equal(lock.getSnapshot().covered, true);
  assert.equal(lock.getSnapshot().locked, true);
  lock.appStateChanged("active");
  assert.equal(lock.getSnapshot().locked, true);
});

test("cancellation, concurrent auth, and backgrounding during authentication never unlock", () => {
  const lock = new AppLockController();
  assert.equal(lock.beginAuthentication(), true);
  assert.equal(lock.beginAuthentication(), false);
  lock.finishAuthentication(false);
  assert.equal(lock.getSnapshot().locked, true);
  lock.beginAuthentication();
  lock.appStateChanged("background");
  lock.appStateChanged("active");
  lock.finishAuthentication(true);
  assert.equal(lock.getSnapshot().locked, true);
});

test("turning off error reports disables the native SDK and privacy writes preserve other choices", async () => {
  globalThis.__DEV__ = false;
  const { initializeErrorReporting } =
    await import("../lib/error-reporting.ts");
  const { getPrivacyPreferences, setPrivacyPreference } =
    await import("./privacy-store.ts");
  await initializeErrorReporting();
  assert.equal(fixture.sentry.nativeEnabled, true);
  await setPrivacyPreference("errorReports", false);
  assert.equal(fixture.sentry.client.getOptions().enabled, false);
  await new Promise(setImmediate);
  assert.equal(fixture.sentry.nativeEnabled, false);
  await Promise.all([
    setPrivacyPreference("analytics", false),
    setPrivacyPreference("appLock", true),
  ]);
  assert.equal(getPrivacyPreferences().analytics, false);
  assert.equal(getPrivacyPreferences().appLock, true);
  assert.equal(fixture.sentry.starts, 1);
  await setPrivacyPreference("errorReports", true);
  await new Promise(setImmediate);
  assert.equal(fixture.sentry.starts, 2);
  assert.equal(fixture.sentry.nativeEnabled, true);
  assert.equal(
    JSON.parse(fixture.storage.get("anarlog:device-privacy")).analytics,
    false,
  );
});

test("native SDK reports that skip the error scrubber stay off", async () => {
  globalThis.__DEV__ = false;
  const { initializeErrorReporting } =
    await import("../lib/error-reporting.ts");
  await initializeErrorReporting();
  assert.equal(fixture.sentry.client.getOptions().enableNative, false);
});

test("analytics opt-out aborts in-flight requests and prevents subsequent events", async () => {
  globalThis.__DEV__ = false;
  const { captureAnalytics } = await import("../lib/analytics.ts");
  const { setPrivacyPreference } = await import("./privacy-store.ts");
  await setPrivacyPreference("analytics", true);
  const originalFetch = globalThis.fetch;
  let signal;
  let calls = 0;
  let started;
  const requestStarted = new Promise((resolve) => {
    started = resolve;
  });
  globalThis.fetch = async (_url, options) => {
    calls++;
    signal = options.signal;
    started();
    return new Promise((_resolve, reject) =>
      signal.addEventListener("abort", () => reject(new Error("aborted"))),
    );
  };
  try {
    captureAnalytics("note_opened");
    await requestStarted;
    await setPrivacyPreference("analytics", false);
    assert.equal(signal.aborted, true);
    captureAnalytics("note_created");
    await new Promise(setImmediate);
    assert.equal(calls, 1);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("analytics never send an event or property missing from the allowlist", async () => {
  globalThis.__DEV__ = false;
  const { captureAnalytics } = await import("../lib/analytics.ts");
  const { setPrivacyPreference } = await import("./privacy-store.ts");
  await setPrivacyPreference("analytics", true);
  const originalFetch = globalThis.fetch;
  const sent = [];
  globalThis.fetch = async (_url, options) => {
    sent.push(JSON.parse(options.body));
    return new Response(null, { status: 200 });
  };
  try {
    captureAnalytics("meeting_title_viewed", { entry_point: "mobile_note" });
    captureAnalytics("note_opened", {
      entry_point: "mobile_note",
      word_count: 12,
    });
    for (let attempt = 0; attempt < 100 && sent.length === 0; attempt++) {
      await new Promise(setImmediate);
    }
    await new Promise(setImmediate);
    assert.deepEqual(
      sent.map(({ event }) => event),
      ["note_opened"],
    );
    assert.equal(sent[0].properties.entry_point, "mobile_note");
    assert.equal("word_count" in sent[0].properties, false);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("signed-in analytics join the account and sign-out starts a fresh anonymous id", async () => {
  const userId = randomUUID();
  globalThis.__DEV__ = false;
  const { captureAnalytics, identifyAnalytics, resetAnalytics } =
    await import("../lib/analytics.ts");
  const { setPrivacyPreference } = await import("./privacy-store.ts");
  await setPrivacyPreference("analytics", true);
  const originalFetch = globalThis.fetch;
  const sent = [];
  globalThis.fetch = async (_url, options) => {
    sent.push(JSON.parse(options.body));
    return new Response(null, { status: 200 });
  };
  const sentEvent = async (name) => {
    for (let attempt = 0; attempt < 100; attempt++) {
      const event = sent.find((candidate) => candidate.event === name);
      if (event) return event.properties;
      await new Promise(setImmediate);
    }
    assert.fail(`${name} was not sent`);
  };
  try {
    captureAnalytics("note_opened");
    const anonymousId = (await sentEvent("note_opened")).distinct_id;

    identifyAnalytics(userId);
    captureAnalytics("note_created");
    const identify = await sentEvent("$identify");
    assert.equal(identify.distinct_id, userId);
    assert.equal(identify.$anon_distinct_id, anonymousId);
    assert.equal((await sentEvent("note_created")).distinct_id, userId);

    resetAnalytics();
    captureAnalytics("note_edited");
    const signedOutId = (await sentEvent("note_edited")).distinct_id;
    assert.notEqual(signedOutId, userId);
    assert.notEqual(signedOutId, anonymousId);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

const launchAnalytics = (launch) =>
  import(new URL(`../lib/analytics.ts?launch=${launch}`, import.meta.url).href);

async function withRecordedAnalytics(run) {
  globalThis.__DEV__ = false;
  const { setPrivacyPreference } = await import("./privacy-store.ts");
  await setPrivacyPreference("analytics", true);
  const originalFetch = globalThis.fetch;
  const sent = [];
  globalThis.fetch = async (_url, options) => {
    sent.push(JSON.parse(options.body));
    return new Response(null, { status: 200 });
  };
  const sentEvent = async (event, distinctId) => {
    for (let attempt = 0; attempt < 100; attempt++) {
      const match = sent.find(
        (candidate) =>
          candidate.event === event &&
          (distinctId === undefined ||
            candidate.properties.distinct_id === distinctId),
      );
      if (match) return match.properties;
      await new Promise(setImmediate);
    }
    assert.fail(`${event} was not sent`);
  };
  try {
    await run(sentEvent, sent);
  } finally {
    globalThis.fetch = originalFetch;
  }
}

async function signInOnLaunch(launch, sentEvent, userId) {
  const analytics = await launchAnalytics(launch);
  analytics.identifyAnalytics(null);
  analytics.captureAnalytics("$app_opened");
  analytics.identifyAnalytics(userId);
  const identify = await sentEvent("$identify", userId);
  assert.ok(identify.$anon_distinct_id);
  return identify;
}

test("switching accounts without signing out does not reuse the previous account's anonymous id or session", () =>
  withRecordedAnalytics(async (sentEvent) => {
    const [accountA, accountB] = [randomUUID(), randomUUID()];
    const { captureAnalytics, identifyAnalytics } =
      await launchAnalytics("switch");
    identifyAnalytics(null);
    captureAnalytics("note_opened");
    identifyAnalytics(accountA);
    identifyAnalytics(accountB);
    captureAnalytics("note_created");
    const beforeSignIn = await sentEvent("note_opened");
    const first = await sentEvent("$identify", accountA);
    const second = await sentEvent("$identify", accountB);
    const afterSwitch = await sentEvent("note_created");

    assert.equal(first.$anon_distinct_id, beforeSignIn.distinct_id);
    assert.notEqual(second.$anon_distinct_id, first.$anon_distinct_id);
    assert.notEqual(second.$session_id, first.$session_id);
    assert.equal(afterSwitch.distinct_id, accountB);
    assert.equal(afterSwitch.$session_id, second.$session_id);
  }));

test("a warm relaunch with the account still signed in keeps every event on the account without relinking", () =>
  withRecordedAnalytics(async (sentEvent, sent) => {
    const account = randomUUID();
    await signInOnLaunch("warm-first", sentEvent, account);
    const analyticsStorage = () =>
      [...fixture.storage].filter(([key]) =>
        key.startsWith("anarlog:analytics:"),
      );
    const storedAfterFirstLaunch = analyticsStorage();

    const { captureAnalytics, identifyAnalytics } =
      await launchAnalytics("warm-second");
    captureAnalytics("note_opened");
    identifyAnalytics(account);
    captureAnalytics("note_created");
    const beforeRestore = await sentEvent("note_opened");
    const afterRestore = await sentEvent("note_created");
    for (let attempt = 0; attempt < 10; attempt++) {
      await new Promise(setImmediate);
    }

    assert.equal(beforeRestore.distinct_id, account);
    assert.equal(afterRestore.distinct_id, account);
    assert.equal(afterRestore.$session_id, beforeRestore.$session_id);
    assert.equal(
      sent.filter(
        (event) =>
          event.event === "$identify" &&
          event.properties.distinct_id === account,
      ).length,
      1,
    );
    assert.deepEqual(analyticsStorage(), storedAfterFirstLaunch);
  }));

test("a signed-out launch never sends events under the anonymous id linked to the previous account", () =>
  withRecordedAnalytics(async (sentEvent) => {
    const account = randomUUID();
    const previous = await signInOnLaunch(
      "signed-out-first",
      sentEvent,
      account,
    );

    const second = await launchAnalytics("signed-out-second");
    second.captureAnalytics("note_opened");
    second.identifyAnalytics(null);
    second.captureAnalytics("note_created");
    const beforeRestore = await sentEvent("note_opened");
    const signedOut = await sentEvent("note_created");

    const third = await launchAnalytics("signed-out-third");
    third.captureAnalytics("note_edited");
    const nextLaunch = await sentEvent("note_edited");

    assert.equal(beforeRestore.distinct_id, account);
    assert.notEqual(signedOut.distinct_id, previous.$anon_distinct_id);
    assert.notEqual(signedOut.distinct_id, account);
    assert.notEqual(signedOut.$session_id, beforeRestore.$session_id);
    assert.equal(nextLaunch.distinct_id, signedOut.distinct_id);
  }));

test("signing into another account after a restart keeps its first events on its own identity and session", () =>
  withRecordedAnalytics(async (sentEvent) => {
    const [accountA, accountB] = [randomUUID(), randomUUID()];
    const previous = await signInOnLaunch("handoff-first", sentEvent, accountA);

    const { captureAnalytics, identifyAnalytics } =
      await launchAnalytics("handoff-second");
    identifyAnalytics(accountB);
    captureAnalytics("user_signed_in");
    const identify = await sentEvent("$identify", accountB);
    const signedIn = await sentEvent("user_signed_in");

    assert.notEqual(identify.$anon_distinct_id, previous.$anon_distinct_id);
    assert.equal(signedIn.distinct_id, accountB);
    assert.equal(signedIn.$session_id, identify.$session_id);
  }));

test("an anonymous id is linked to an account only after that link is saved", () =>
  withRecordedAnalytics(async (sentEvent) => {
    const [accountA, accountB] = [randomUUID(), randomUUID()];
    const first = await launchAnalytics("unsaved-first");
    first.identifyAnalytics(null);
    first.captureAnalytics("note_opened");
    const anonymousId = (await sentEvent("note_opened")).distinct_id;
    fixture.storage.set = () => {
      throw new Error("storage unavailable");
    };
    let unsaved;
    try {
      first.identifyAnalytics(accountA);
      unsaved = await sentEvent("$identify", accountA);
    } finally {
      delete fixture.storage.set;
    }

    const second = await launchAnalytics("unsaved-second");
    second.identifyAnalytics(accountB);
    const saved = await sentEvent("$identify", accountB);

    assert.equal(unsaved.$anon_distinct_id, undefined);
    assert.equal(saved.$anon_distinct_id, anonymousId);
  }));

test("an upgraded install keeps its legacy anonymous id and links it at the first sign-in", () =>
  withRecordedAnalytics(async (sentEvent) => {
    const account = randomUUID();
    for (const key of [...fixture.storage.keys()]) {
      if (key.startsWith("anarlog:analytics:")) fixture.storage.delete(key);
    }
    const legacyId = "6f1d2c3b-4a5e-4f60-8b7c-9d0e1f2a3b4c";
    fixture.storage.set("anarlog:analytics:distinct-id", legacyId);

    const upgraded = await launchAnalytics("legacy-upgrade");
    upgraded.identifyAnalytics(null);
    upgraded.captureAnalytics("note_opened");
    const opened = await sentEvent("note_opened");
    upgraded.identifyAnalytics(account);
    const identify = await sentEvent("$identify", account);

    assert.equal(opened.distinct_id, legacyId);
    assert.equal(identify.$anon_distinct_id, legacyId);
  }));

test("first-run usage data opt-out stops analytics and error reports in one write", async () => {
  globalThis.__DEV__ = false;
  const { captureAnalytics } = await import("../lib/analytics.ts");
  const { initializeErrorReporting } =
    await import("../lib/error-reporting.ts");
  const {
    getPrivacyPreferences,
    setUsageDataSharing,
    subscribePrivacyPreferences,
  } = await import("./privacy-store.ts");
  const sharing = ({ analytics, errorReports }) => ({
    analytics,
    errorReports,
  });
  const stored = () =>
    sharing(JSON.parse(fixture.storage.get("anarlog:device-privacy")));
  await initializeErrorReporting();
  await setUsageDataSharing(true);
  await new Promise(setImmediate);
  assert.deepEqual(stored(), { analytics: true, errorReports: true });
  assert.equal(fixture.sentry.nativeEnabled, true);

  const originalFetch = globalThis.fetch;
  let signal;
  let calls = 0;
  let started;
  const requestStarted = new Promise((resolve) => {
    started = resolve;
  });
  globalThis.fetch = async (_url, options) => {
    calls++;
    signal = options.signal;
    started();
    return new Promise((_resolve, reject) =>
      signal.addEventListener("abort", () => reject(new Error("aborted"))),
    );
  };
  const published = [];
  const unsubscribe = subscribePrivacyPreferences(() =>
    published.push(sharing(getPrivacyPreferences())),
  );
  try {
    captureAnalytics("note_opened");
    await requestStarted;
    await setUsageDataSharing(false);
    assert.deepEqual(published, [{ analytics: false, errorReports: false }]);
    assert.deepEqual(stored(), { analytics: false, errorReports: false });
    assert.equal(signal.aborted, true);
    assert.equal(fixture.sentry.client.getOptions().enabled, false);
    assert.equal(fixture.sentry.client.getOptions().beforeSend({}), null);
    captureAnalytics("note_created");
    await new Promise(setImmediate);
    assert.equal(calls, 1);
    assert.equal(fixture.sentry.nativeEnabled, false);
  } finally {
    unsubscribe();
    globalThis.fetch = originalFetch;
  }
});

test("every provider keeps its key on this device and restores its own setup", async () => {
  for (const kind of ["stt", "llm"]) {
    for (const definition of providersFor(kind).filter(
      ({ id }) => !isBuiltInProvider(id) && !isSubscriptionProvider(id),
    )) {
      const tag = `${kind}/${definition.id}`;
      fixture.db.exec("DELETE FROM app_settings");
      const config = {
        ...defaultProviderConfig(kind, definition.id),
        baseUrl: definition.baseUrl || "https://gateway.example/v1",
        model: definition.model || "test-model",
      };
      await saveProviderSetup("account-a", kind, config, "synthetic-key");
      assert.deepEqual(
        await readProviderSetup("account-a", kind, definition.id),
        config,
        tag,
      );
      assert.equal(
        (await readProviderConfig("account-a", kind)).provider,
        "anarlog",
        tag,
      );
      await saveProviderConfig("account-a", kind, config);
      assert.deepEqual(
        await readProviderConfig("account-a", kind),
        config,
        tag,
      );
      assert.equal(
        fixture.keys.get(providerStorageKey("account-a", kind, definition.id))
          .options.keychainAccessible,
        "device-only",
        tag,
      );
      assert.ok(
        !fixture.db
          .prepare("SELECT value_json FROM app_settings")
          .all()
          .some((row) => row.value_json.includes("synthetic-key")),
        tag,
      );
      assert.deepEqual(
        await readProviderSetup("account-b", kind, definition.id),
        defaultProviderConfig(kind, definition.id),
        tag,
      );
      await removeProviderKey("account-a", kind, definition.id);
      assert.ok(
        !fixture.keys.has(providerStorageKey("account-a", kind, definition.id)),
        tag,
      );
    }
  }
});

{
  const definition = providersFor("stt").find(({ id }) => id === "assemblyai");
  test("native provider audio is delegated to the desktop adapter with cancellation", async () => {
    const controller = new AbortController();
    const response = await requestProviderTranscription(
      { uri: "file:///documents/sessions/test/audio.wav", size: 100 },
      "audio/wav",
      {
        ...defaultProviderConfig("stt", definition.id),
        apiKey: "synthetic-key",
      },
      {
        ...DEFAULT_PREFERENCES,
        spoken_languages: ["ko", "en"],
        personalization_dictionary_terms: ["Anarlog"],
      },
      controller.signal,
    );
    assert.equal(fixture.nativeRequest.request.provider, definition.id);
    assert.equal(
      fixture.nativeRequest.request.file_uri,
      "file:///documents/sessions/test/audio.wav",
    );
    assert.equal(fixture.nativeRequest.request.api_key, "synthetic-key");
    assert.equal(fixture.nativeRequest.signal, controller.signal);
    assert.deepEqual(fixture.nativeRequest.request.params.languages, [
      "ko",
      "en",
    ]);
    assert.deepEqual(fixture.nativeRequest.request.params.keywords, [
      "Anarlog",
    ]);
    assert.equal(fixture.requests.length, 0);
    assert.equal(
      normalizeTranscriptionResponse(definition.id, JSON.parse(response.body))
        .results.channels[0].alternatives[0].transcript,
      "Hello",
    );
  });
}

test("native transcription preserves an already aborted signal", async () => {
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(
    requestProviderTranscription(
      { uri: "file:///audio.wav", size: 100 },
      "audio/wav",
      {
        ...defaultProviderConfig("stt", "assemblyai"),
        apiKey: "synthetic-key",
      },
      DEFAULT_PREFERENCES,
      controller.signal,
    ),
    { name: "AbortError" },
  );
});

for (const definition of providersFor("llm").filter(({ id }) =>
  [
    "openai",
    "anthropic",
    "google_generative_ai",
    "azure_openai",
    "azure_ai",
  ].includes(id),
)) {
  test(`${definition.name} generates and persists a summary with its authentication format`, async () => {
    createNote();
    const config = {
      ...defaultProviderConfig("llm", definition.id),
      baseUrl: definition.baseUrl || "https://gateway.example/v1",
      model: "test-model",
    };
    await saveProviderConfig(null, "llm", config, "synthetic-key");
    fixture.respond = () =>
      Response.json(
        definition.id === "anthropic"
          ? { content: [{ type: "text", text: "Summary" }] }
          : definition.id === "google_generative_ai"
            ? {
                candidates: [
                  {
                    content: {
                      parts: [
                        { thought: true, text: "Private reasoning" },
                        { text: "Summary" },
                      ],
                    },
                  },
                ],
              }
            : { choices: [{ message: { content: "Summary" } }] },
      );
    await summarizeSession("note-1");
    const { url, options } = fixture.requests[0];
    assert.equal(new URL(url).origin, new URL(config.baseUrl).origin);
    assert.equal(options.redirect, "error");
    assert.ok(options.signal instanceof AbortSignal);
    const body = JSON.parse(options.body);
    if (definition.id === "anthropic") {
      assert.ok(url.endsWith("/messages"));
      assert.equal(options.headers["x-api-key"], "synthetic-key");
      assert.equal(options.headers["anthropic-version"], "2023-06-01");
      assert.ok(body.system);
    } else if (definition.id === "google_generative_ai") {
      assert.ok(url.endsWith("/models/test-model:generateContent"));
      assert.equal(options.headers["x-goog-api-key"], "synthetic-key");
      assert.ok(body.systemInstruction.parts[0].text);
      assert.ok(body.contents[0].parts[0].text.includes("Ship the app"));
    } else {
      assert.ok(url.endsWith("/chat/completions"));
      assert.equal(body.model, "test-model");
      assert.equal(
        options.headers[
          definition.id === "azure_openai" ? "api-key" : "Authorization"
        ],
        definition.id === "azure_openai"
          ? "synthetic-key"
          : "Bearer synthetic-key",
      );
      if (definition.id === "azure_ai")
        assert.equal(options.headers["api-key"], "synthetic-key");
    }
    assert.equal(
      fixture.db
        .prepare("SELECT body FROM session_documents WHERE kind = 'summary'")
        .get().body,
      "Summary",
    );
  });
}

test("native file and response limits remain permanent failures", async () => {
  for (const [tag, code] of [
    ["AudioTooLarge", "audio_too_large"],
    ["AudioMissing", "audio_missing"],
    ["ResponseTooLarge", "stt_response_too_large"],
  ]) {
    fixture.nativeError = { tag, inner: { maxMegabytes: 25n } };
    await assert.rejects(
      requestProviderTranscription(
        { uri: "file:///audio.wav", size: 100 },
        "audio/wav",
        { ...defaultProviderConfig("stt", "openai"), apiKey: "synthetic-key" },
        DEFAULT_PREFERENCES,
        new AbortController().signal,
      ),
      (error) => error.code === code,
    );
  }
});

test("Azure resource URLs use the v1 endpoint without duplicating its path", async () => {
  const { summaryRequest } = await import("../data/provider-summary.ts");
  for (const baseUrl of [
    "https://resource.openai.azure.com",
    "https://resource.openai.azure.com/openai",
    "https://resource.openai.azure.com/openai/v1",
  ]) {
    const request = summaryRequest(
      {
        provider: "azure_openai",
        baseUrl,
        model: "my-deployment",
        apiKey: "synthetic-key",
      },
      "Summarize",
      "Notes",
      "",
    );
    assert.equal(
      request.url,
      "https://resource.openai.azure.com/openai/v1/chat/completions",
    );
    assert.equal(request.body.model, "my-deployment");
    assert.equal(request.headers["api-key"], "synthetic-key");
    assert.ok(!request.headers.Authorization);
  }
});

const { discoverProviderModels, parseProviderModels } =
  await import("./provider-models.ts");
const { presetProviderModels } = await import("./provider-model-catalog.ts");

for (const definition of providersFor("llm").filter(
  ({ id }) =>
    [
      "openai",
      "anthropic",
      "google_generative_ai",
      "azure_openai",
      "azure_ai",
      "venice",
    ].includes(id) && !presetProviderModels("llm", id),
)) {
  test(`${definition.name} discovers selectable models with its device key and authentication headers`, async () => {
    const config = {
      ...defaultProviderConfig("llm", definition.id),
      baseUrl: definition.baseUrl || "https://provider.example.test",
    };
    await saveProviderConnection(
      "account-a",
      "llm",
      config,
      "synthetic-discovery-key",
    );
    fixture.respond = () =>
      Response.json(
        definition.id === "google_generative_ai"
          ? {
              models: [
                {
                  name: "models/test-chat",
                  supportedGenerationMethods: ["generateContent"],
                },
              ],
            }
          : { data: [{ id: "test-chat", type: "text" }] },
      );
    assert.deepEqual(
      await discoverProviderModels(
        "account-a",
        config,
        new AbortController().signal,
      ),
      ["test-chat"],
    );
    const { url, options } = fixture.requests[0];
    assert.equal(
      url,
      `${config.baseUrl}${definition.id === "azure_openai" ? "/openai/models?api-version=2024-10-21" : definition.id === "venice" ? "/models?type=text" : "/models"}`,
    );
    const header =
      definition.id === "google_generative_ai"
        ? "x-goog-api-key"
        : definition.id === "anthropic"
          ? "x-api-key"
          : definition.id.startsWith("azure_")
            ? "api-key"
            : "Authorization";
    assert.equal(
      options.headers[header],
      `${header === "Authorization" ? "Bearer " : ""}synthetic-discovery-key`,
    );
    assert.equal(options.redirect, "error");
    assert.ok(!url.includes("synthetic-discovery-key"));
    assert.equal(
      (await readProviderSetup("account-a", "llm", definition.id)).model,
      "",
    );
    assert.equal(
      (await readProviderConfig("account-a", "llm")).provider,
      "anarlog",
    );
  });
}

test("model discovery excludes non-text models and keeps custom IDs and Cohere model names", () => {
  assert.deepEqual(
    parseProviderModels("openrouter", {
      data: [
        { id: "chat-model" },
        { id: "chat-model" },
        { id: "my-custom-model" },
        { id: "embedding-model" },
        { id: "speech-transcribe" },
        { id: "vision-only", architecture: { output_modalities: ["image"] } },
        { id: "speech-only", architecture: { input_modalities: ["audio"] } },
        { id: "no-chat", capabilities: { completion_chat: false } },
        { id: "bad\nmodel" },
        { id: "a".repeat(201) },
        null,
      ],
    }),
    ["chat-model", "my-custom-model"],
  );
  assert.deepEqual(
    parseProviderModels("cohere", {
      models: [
        { name: "command-a", endpoints: ["chat"] },
        { name: "classify", endpoints: ["classify"] },
      ],
    }),
    ["command-a"],
  );
  assert.deepEqual(
    parseProviderModels("google_generative_ai", {
      models: [
        {
          name: "models/gemini-chat",
          supportedGenerationMethods: ["generateContent"],
        },
        {
          name: "models/embedding",
          supportedGenerationMethods: ["embedContent"],
        },
      ],
    }),
    ["gemini-chat"],
  );
  assert.throws(() => parseProviderModels("openai", {}), /Invalid model list/);
});

test("model discovery accepts provider object types and still excludes non-chat capabilities", () => {
  assert.deepEqual(
    parseProviderModels("anthropic", {
      data: [{ id: "claude-sonnet-4-6", type: "model" }],
    }),
    ["claude-sonnet-4-6"],
  );
  assert.deepEqual(
    parseProviderModels("mistral", {
      data: [
        {
          id: "mistral-small-latest",
          type: "base",
          capabilities: { completion_chat: true },
        },
        {
          id: "ft:my-model",
          type: "fine-tuned",
          capabilities: { completion_chat: true },
        },
        {
          id: "no-chat",
          type: "base",
          capabilities: { completion_chat: false },
        },
        { id: "vector-model", type: "embedding" },
      ],
    }),
    ["ft:my-model", "mistral-small-latest"],
  );
});

test("model discovery preserves manual selection on empty, malformed, oversized, or failed responses", async () => {
  const config = {
    ...defaultProviderConfig("llm", "openai"),
    model: "my-manual-model",
  };
  await saveProviderConfig("account-a", "llm", config, "synthetic-key");
  fixture.respond = () => Response.json({ data: [] });
  assert.deepEqual(
    await discoverProviderModels(
      "account-a",
      config,
      new AbortController().signal,
    ),
    [],
  );
  for (const response of [
    () => new Response("private-provider-error-body", { status: 401 }),
    () => new Response("not-json"),
    () =>
      Response.json(
        { data: [] },
        { headers: { "content-length": String(9 * 1024 * 1024) } },
      ),
    () => new Response("x".repeat(8 * 1024 * 1024 + 1)),
  ]) {
    fixture.respond = response;
    await assert.rejects(
      discoverProviderModels("account-a", config, new AbortController().signal),
      { message: "Couldn’t load models. Retry or enter a model ID." },
    );
    assert.equal(
      (await readProviderConfig("account-a", "llm")).model,
      "my-manual-model",
    );
  }
});

test("discovery never uses another account's key or a stale custom endpoint", async () => {
  const config = {
    ...defaultProviderConfig("llm", "custom"),
    baseUrl: "https://old.example.test",
  };
  await saveProviderConnection("account-a", "llm", config, "synthetic-key");
  await assert.rejects(
    discoverProviderModels(
      "account-b",
      { ...defaultProviderConfig("llm", "openai") },
      new AbortController().signal,
    ),
    /Add an API key/,
  );
  await saveProviderConnection(
    "account-a",
    "llm",
    { ...config, baseUrl: "https://new.example.test" },
    "replacement-key",
  );
  await assert.rejects(
    discoverProviderModels("account-a", config, new AbortController().signal),
    /connection changed/,
  );
  assert.equal(fixture.requests.length, 0);
});

test("discovery aborts requests when leaving the picker", async () => {
  const config = defaultProviderConfig("llm", "openai");
  await saveProviderConnection("account-a", "llm", config, "synthetic-key");
  const before = new AbortController();
  before.abort();
  await assert.rejects(
    discoverProviderModels("account-a", config, before.signal),
    { name: "AbortError" },
  );
  assert.equal(fixture.requests.length, 0);
  const during = new AbortController();
  fixture.respond = (_url, { signal }) => {
    during.abort();
    assert.equal(signal.aborted, true);
    throw new Error("aborted");
  };
  await assert.rejects(
    discoverProviderModels("account-a", config, during.signal),
    /Couldn’t load models/,
  );
});

test("Azure model discovery normalizes the configured endpoint", async () => {
  for (const suffix of ["", "/openai", "/openai/v1"]) {
    fixture.requests = [];
    const config = {
      ...defaultProviderConfig("llm", "azure_openai"),
      baseUrl: `https://azure.example.test${suffix}`,
    };
    await saveProviderConnection("account-a", "llm", config, "synthetic-key");
    fixture.respond = () => Response.json({ data: [{ id: "my-deployment" }] });
    await discoverProviderModels(
      "account-a",
      config,
      new AbortController().signal,
    );
    assert.equal(
      fixture.requests[0].url,
      "https://azure.example.test/openai/models?api-version=2024-10-21",
      suffix || "root",
    );
  }
});

test("mobile summaries persist generated titles without overwriting concurrent renames or partially saving", async () => {
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  for (const scenario of [
    "automatic",
    "manual",
    "renamed",
    "failed-title",
    "stale-summary",
    "failed-save",
  ]) {
    fixture.db.exec("DELETE FROM session_documents; DELETE FROM sessions;");
    createNote();
    fixture.db
      .prepare("UPDATE sessions SET title = '' WHERE id = 'note-1'")
      .run();
    fixture.respond = (_url, options) => {
      if (options.headers["x-char-task"] === "title") {
        if (scenario === "failed-title")
          throw new Error("Title request failed");
        if (scenario === "renamed")
          fixture.db
            .prepare(
              "UPDATE sessions SET title = 'My title' WHERE id = 'note-1'",
            )
            .run();
        if (scenario === "failed-save")
          fixture.db.exec(
            "CREATE TRIGGER reject_generated_title BEFORE UPDATE OF title ON sessions BEGIN SELECT RAISE(ABORT, 'Title write failed'); END;",
          );
        if (scenario === "stale-summary")
          fixture.db
            .prepare(
              "INSERT INTO session_documents (id, session_id, kind, body) VALUES ('other-summary', 'note-1', 'summary', 'My summary')",
            )
            .run();
        return Response.json({
          choices: [{ message: { content: "Mobile launch planning" } }],
        });
      }
      return Response.json({
        choices: [
          { message: { content: "## Decisions\nShip the mobile app." } },
        ],
      });
    };
    const result = summarizeSession("note-1", {
      automatic: scenario !== "manual",
    });
    if (["stale-summary", "failed-save"].includes(scenario)) {
      await assert.rejects(result);
      assert.equal(
        fixture.db
          .prepare("SELECT title FROM sessions WHERE id = 'note-1'")
          .get().title,
        "",
      );
      assert.equal(
        fixture.db
          .prepare(
            "SELECT count(*) AS count FROM session_documents WHERE id = 'summary:note-1'",
          )
          .get().count,
        0,
      );
    } else {
      await result;
      assert.equal(
        fixture.db
          .prepare("SELECT title FROM sessions WHERE id = 'note-1'")
          .get().title,
        scenario === "renamed"
          ? "My title"
          : scenario === "failed-title"
            ? ""
            : "Mobile launch planning",
      );
      assert.equal(
        fixture.db
          .prepare(
            "SELECT body FROM session_documents WHERE id = 'summary:note-1'",
          )
          .get().body,
        "## Decisions\nShip the mobile app.",
      );
    }
  }
});

test("automatic summaries preserve memos and never overwrite an existing summary", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const memo = fixture.db
    .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
    .get().body;
  await summarizeSession("note-1", { automatic: true });
  assert.equal(fixture.requests.length, 1);
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
      .get().body,
    memo,
  );
  fixture.db
    .prepare(
      "UPDATE session_documents SET body = 'My edited summary' WHERE kind = 'summary'",
    )
    .run();
  await summarizeSession("note-1", { automatic: true });
  assert.equal(fixture.requests.length, 1);
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE kind = 'summary'")
      .get().body,
    "My edited summary",
  );
});

test("summary recovery resumes persisted local work after restart but ignores a synced transcript alone", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  insertTranscript(
    Array.from({ length: 30 }, (_, index) => `planning-${index}`),
  );
  fixture.db
    .prepare(`INSERT INTO session_attachments (id, session_id, source_type, metadata_json)
    VALUES ('session-audio:note-1', 'note-1', 'session_audio', '{"transcript_status":"complete"}')`)
    .run();
  await queryClient.fetchQuery(summaryRecoveryOptions("note-1"));
  assert.equal(fixture.requests.length, 0);
  assert.equal(summaryCount(), 0);

  const job = pendingSummaryStatement("note-1");
  fixture.db.prepare(job.sql).run(...job.params);
  fixture.respond = () => {
    throw new Error("Interrupted summary request");
  };
  await assert.rejects(
    summarizeSession("note-1", { automatic: true }),
    /Interrupted/,
  );
  const pending = () =>
    fixture.db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(`${PENDING_SUMMARY_PREFIX}note-1`);
  assert.ok(pending());

  queryClient.clear();
  fixture.respond = () =>
    Response.json({ choices: [{ message: { content: "Recovered summary" } }] });
  await queryClient.fetchQuery(summaryRecoveryOptions("note-1"));
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'summary:note-1'")
      .get().body,
    "Recovered summary",
  );
  assert.equal(summaryCount(), 1);
  assert.equal(pending(), undefined);
  const requests = fixture.requests.length;
  queryClient.clear();
  await queryClient.fetchQuery(summaryRecoveryOptions("note-1"));
  assert.equal(fixture.requests.length, requests);
});

test("automatic and manual summary requests share an in-flight generation", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  let release;
  fixture.respond = () =>
    new Promise((resolve) => {
      release = resolve;
    });
  const automatic = summarizeSession("note-1", { automatic: true });
  const manual = summarizeSession("note-1");
  assert.equal(automatic, manual);
  while (!release) await new Promise((resolve) => setImmediate(resolve));
  release(
    Response.json({ choices: [{ message: { content: "Finished summary" } }] }),
  );
  await Promise.all([automatic, manual]);
  assert.equal(fixture.requests.length, 1);
  assert.equal(
    fixture.db
      .prepare(
        "SELECT COUNT(*) AS count FROM session_documents WHERE kind = 'summary'",
      )
      .get().count,
    1,
  );
});

test("completed transcription fills an empty desktop summary without creating a duplicate", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  fixture.db
    .prepare("UPDATE sessions SET title = 'Planning' WHERE id = 'note-1'")
    .run();
  const placeholder = JSON.stringify({
    type: "doc",
    content: [
      {
        type: "heading",
        attrs: { level: 1 },
        content: [{ type: "text", text: "Planning" }],
      },
      { type: "paragraph" },
    ],
  });
  fixture.db
    .prepare(
      "INSERT INTO session_documents (id, session_id, kind, title, body_format, body) VALUES ('desktop-summary', 'note-1', ?, 'Key decisions', 'prosemirror_json', ?)",
    )
    .run("template_output", placeholder);
  generateSummaryAfterTranscription("note-1");
  await summarizeSession("note-1", { automatic: true });
  assert.equal(fixture.requests.length, 1);
  const documents = fixture.db
    .prepare(
      "SELECT id, title, body, body_format FROM session_documents WHERE kind IN ('summary', 'template_output')",
    )
    .all();
  assert.equal(documents.length, 1);
  assert.equal(documents[0].id, "desktop-summary");
  assert.equal(documents[0].title, "Key decisions");
  assert.equal(documents[0].body, "## Decisions\nShip the mobile app.");
  assert.equal(documents[0].body_format, "markdown");
  fixture.db
    .prepare(
      "UPDATE session_documents SET body = 'Edited template summary' WHERE id = 'desktop-summary'",
    )
    .run();
  await summarizeSession("note-1", { automatic: true });
  assert.equal(
    fixture.db
      .prepare(
        "SELECT body FROM session_documents WHERE id = 'desktop-summary'",
      )
      .get().body,
    "Edited template summary",
  );
  await summarizeSession("note-1");
  assert.equal(
    fixture.db
      .prepare(
        "SELECT count(*) AS count FROM session_documents WHERE kind IN ('summary', 'template_output')",
      )
      .get().count,
    1,
  );
});

test("automatic generation preserves a summary edited during generation even when its timestamp is unchanged", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  fixture.db
    .prepare(
      "INSERT INTO session_documents (id, session_id, kind, body, updated_at) VALUES ('summary-1', 'note-1', 'summary', '', 'same-time')",
    )
    .run();
  fixture.respond = () => {
    fixture.db
      .prepare(
        "UPDATE session_documents SET body = 'Edited on desktop' WHERE id = 'summary-1'",
      )
      .run();
    return Response.json({
      choices: [{ message: { content: "Generated summary" } }],
    });
  };
  await assert.rejects(
    summarizeSession("note-1", { automatic: true }),
    /note changed/,
  );
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'summary-1'")
      .get().body,
    "Edited on desktop",
  );
});

test("automatic summary failure is observable and can be retried without changing memos", async () => {
  const { queryClient } = await import("../lib/query-client.ts");
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const memo = fixture.db
    .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
    .get().body;
  fixture.respond = () => new Response("Rejected", { status: 401 });
  await assert.rejects(
    summarizeSession("note-1", { automatic: true }),
    /API key or sign in/,
  );
  const mutation = queryClient
    .getMutationCache()
    .findAll({ mutationKey: ["session-summary", "note-1"] })
    .at(-1);
  assert.equal(mutation.state.status, "error");
  assert.match(mutation.state.error.message, /API key or sign in/);
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE id = 'note-1'")
      .get().body,
    memo,
  );
  fixture.respond = () =>
    Response.json({ choices: [{ message: { content: "Recovered summary" } }] });
  await summarizeSession("note-1");
  assert.equal(
    fixture.db
      .prepare("SELECT body FROM session_documents WHERE kind = 'summary'")
      .get().body,
    "Recovered summary",
  );
});

test("summaries read the full visible transcript, including uncompact live revisions and speaker names", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  fixture.db
    .prepare(
      "INSERT INTO humans (id, workspace_id, name) VALUES ('speaker-a', 'workspace-a', 'John')",
    )
    .run();
  const word = (id, text, start_ms) => ({
    id,
    text,
    start_ms,
    end_ms: start_ms + 100,
    channel: 0,
    speaker_index: 0,
  });
  fixture.db
    .prepare(
      "INSERT INTO transcripts (id, workspace_id, session_id, words_json, speaker_hints_json) VALUES (?, 'workspace-a', 'note-1', ?, ?)",
    )
    .run(
      "live-transcript",
      JSON.stringify([
        word("first", "First snapshot covers the launch plan", 0),
        word("pricing", "the pricing review and onboarding checklist", 10),
        word("support", "the support rotation for next week", 20),
        word("questions", "and every open question before Friday", 30),
      ]),
      JSON.stringify([
        {
          word_id: "first",
          type: "user_speaker_assignment",
          value: {
            scope: "speaker",
            channel: 0,
            speaker_index: 0,
            human_id: "speaker-a",
          },
        },
      ]),
    );
  fixture.db
    .prepare(
      "INSERT INTO transcript_live_state (transcript_id) VALUES ('live-transcript')",
    )
    .run();
  const addDelta = fixture.db.prepare(
    "INSERT INTO transcript_live_deltas (id, transcript_id, sequence, delta_json) VALUES (?, 'live-transcript', ?, ?)",
  );
  addDelta.run(
    "later",
    2,
    JSON.stringify({
      replaced_ids: ["second"],
      new_words: [word("second", "Corrected ending", 100)],
    }),
  );
  addDelta.run(
    "earlier",
    1,
    JSON.stringify({
      replaced_ids: [],
      new_words: [word("second", "Wrong ending", 100)],
    }),
  );
  fixture.renderedSegments = [
    {
      id: "resolved",
      speaker: "John",
      wordCount: 5,
      startMs: 0,
      text: "First snapshot covers the launch plan the pricing review and onboarding checklist the support rotation for next week and every open question before Friday Corrected ending",
    },
  ];
  const exported = await loadSessionTranscripts("note-1");
  assert.deepEqual(
    JSON.parse(fixture.renderRequest.pending_deltas_json).map(
      (delta) => delta.new_words[0].text,
    ),
    ["Wrong ending", "Corrected ending"],
  );
  assert.ok(
    fixture.renderRequest.humans.some(
      (human) => human.human_id === "speaker-a" && human.name === "John",
    ),
  );
  assert.deepEqual(
    exported.map(({ speaker, text }) => ({ speaker, text })),
    [
      {
        speaker: "John",
        text: "First snapshot covers the launch plan the pricing review and onboarding checklist the support rotation for next week and every open question before Friday Corrected ending",
      },
    ],
  );
  assert.deepEqual(await loadSessionTranscripts("missing-session"), []);
  await summarizeSession("note-1");
  const request = JSON.stringify(JSON.parse(fixture.requests[0].options.body));
  assert.match(request, /John: First snapshot .* Friday Corrected ending/);
  assert.doesNotMatch(request, /Wrong ending/);
});

function insertTranscript(texts) {
  fixture.db
    .prepare(
      "INSERT INTO transcripts (id, workspace_id, session_id, words_json) VALUES ('short-transcript', 'workspace-a', 'note-1', ?)",
    )
    .run(
      JSON.stringify(
        texts.map((text, index) => ({
          id: `word-${index}`,
          text,
          start_ms: index * 100,
          end_ms: index * 100 + 50,
          channel: 0,
        })),
      ),
    );
}

function summaryCount() {
  return fixture.db
    .prepare(
      "SELECT COUNT(*) AS count FROM session_documents WHERE kind = 'summary'",
    )
    .get().count;
}

test("short transcripts skip summaries without a provider request and show a warning", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  insertTranscript(["Cool."]);
  dismissToast();

  await assert.rejects(summarizeSession("note-1", { automatic: true }), {
    name: "SummarySkippedError",
    reason: "Not enough words recorded (1/5 minimum)",
  });
  generateSummaryAfterTranscription("note-1");
  while (!getToast()) await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(getToast(), {
    id: "auto-summary-too-short-note-1",
    tone: "warning",
    title: "No summary",
    description: "Not enough words recorded (1/5 minimum)",
  });
  dismissToast();

  fixture.db.prepare("DELETE FROM transcripts").run();
  insertTranscript(["Sounds", "good", "to", "me", "then."]);
  await assert.rejects(summarizeSession("note-1"), {
    name: "SummarySkippedError",
    reason: "Transcript too short to summarize (23/160 characters minimum)",
  });
  assert.equal(fixture.requests.length, 0);
  assert.equal(summaryCount(), 0);
});

test("a preparation error is replaced by the next successful automatic summary state", async () => {
  const { queryClient } = await import("../lib/query-client.ts");
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  const latestState = () =>
    queryClient
      .getMutationCache()
      .findAll({ mutationKey: ["session-summary", "note-1"] })
      .at(-1).state;
  await assert.rejects(
    summarizeSession("note-1", {
      beforeGenerate: () => {
        throw Error("Memo save failed");
      },
    }),
    /Memo save failed/,
  );
  assert.equal(fixture.requests.length, 0);
  assert.equal(latestState().status, "error");
  await summarizeSession("note-1", { automatic: true });
  assert.equal(latestState().status, "success");
  assert.equal(latestState().error, null);
});

test("Venice model discovery excludes offline and non-text entries", () => {
  assert.deepEqual(
    parseProviderModels("venice", {
      data: [
        {
          id: "venice-uncensored",
          type: "text",
          model_spec: { offline: false },
        },
        { id: "offline-model", type: "text", model_spec: { offline: true } },
        { id: "video-model", type: "video" },
      ],
    }),
    ["venice-uncensored"],
  );
});

test("Scaleway offers Whisper for transcription and only chat models for summaries", async () => {
  const { isListableRemoteSttProvider, parseSttProviderModels } =
    await import("./provider-models.ts");
  const models = {
    data: [
      { id: "whisper-large-v3" },
      { id: "bge-multilingual-gemma2" },
      { id: "lightonocr-3-0.8b" },
      { id: "vision-preview", mode: "image_generation" },
      { id: "llama-3.3-70b-instruct" },
    ],
  };
  assert.equal(isListableRemoteSttProvider("scaleway"), true);
  assert.deepEqual(parseSttProviderModels("scaleway", models), [
    "whisper-large-v3",
  ]);
  assert.deepEqual(parseProviderModels("scaleway", models), [
    "llama-3.3-70b-instruct",
  ]);
});

test("Vertex AI, Cloudflare Workers AI, and remote STT model discovery support live endpoints", async () => {
  const { isListableRemoteSttProvider, parseSttProviderModels } =
    await import("./provider-models.ts");

  assert.equal(isListableRemoteSttProvider("deepgram"), true);
  assert.equal(isListableRemoteSttProvider("soniox"), true);
  assert.equal(isListableRemoteSttProvider("custom"), false);

  assert.deepEqual(
    parseProviderModels("google_vertex_ai", {
      publisherModels: [
        { name: "publishers/google/models/gemini-3.8-flash" },
        { name: "publishers/google/models/text-embedding-005" },
      ],
    }),
    ["google/gemini-3.8-flash"],
  );
  assert.deepEqual(
    parseProviderModels("openrouter", {
      data: [
        {
          id: "vendor/imagine-chat",
          architecture: {
            input_modalities: ["text"],
            output_modalities: ["text"],
          },
        },
        { id: "vendor/veo-video" },
      ],
    }),
    ["vendor/imagine-chat", "vendor/veo-video"],
  );

  assert.deepEqual(
    parseProviderModels("cloudflare_workers_ai", {
      result: [
        {
          id: "cf-uuid-123",
          name: "@cf/meta/llama-4-scout-17b-16e-instruct",
          task: { name: "Text Generation" },
        },
        {
          id: "cf-uuid-456",
          name: "@cf/baai/bge-m3",
          task: { name: "Text Embeddings" },
        },
      ],
    }),
    ["@cf/meta/llama-4-scout-17b-16e-instruct"],
  );

  assert.deepEqual(
    parseSttProviderModels("deepgram", {
      stt: [{ name: "general", canonical_name: "nova-3-general" }],
    }),
    ["nova-3-general"],
  );
  assert.deepEqual(
    parseSttProviderModels("elevenlabs", [
      { model_id: "eleven_multilingual_v2", can_do_text_to_speech: true },
      { model_id: "eleven_english_sts_v2", can_do_text_to_speech: false },
      { model_id: "scribe_v2", can_do_text_to_speech: false },
      { model_id: "scribe_v2_realtime" },
    ]),
    ["scribe_v2", "scribe_v2_realtime"],
  );
  assert.equal(isListableRemoteSttProvider("openrouter"), false);

  await saveProviderSetup(
    "account-a",
    "llm",
    {
      provider: "google_vertex_ai",
      baseUrl:
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi",
      model: "google/gemini-2.5-flash",
    },
    "vertex-key",
  );
  fixture.respond = async (url) => {
    if (String(url).endsWith("/endpoints/openapi/models")) {
      return Response.json({ models: [] });
    }
    if (
      String(url) ===
      "https://us-central1-aiplatform.googleapis.com/v1beta1/publishers/google/models"
    ) {
      return Response.json({
        publisherModels: [
          { name: "publishers/google/models/gemini-2.5-pro" },
          { name: "publishers/google/models/veo-3.0-generate-001" },
          { name: "publishers/google/models/imagen-3.0-generate-002" },
        ],
      });
    }
    return new Response("not found", { status: 404 });
  };
  assert.deepEqual(
    await discoverProviderModels(
      "account-a",
      {
        provider: "google_vertex_ai",
        baseUrl:
          "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi",
        model: "google/gemini-2.5-flash",
      },
      new AbortController().signal,
      "llm",
    ),
    ["google/gemini-2.5-pro"],
  );

  await saveProviderSetup(
    "account-a",
    "llm",
    {
      provider: "cloudflare_workers_ai",
      baseUrl: "https://api.cloudflare.com/client/v4/accounts/acct/ai/v1",
      model: "@cf/openai/gpt-oss-120b",
    },
    "cf-key",
  );
  fixture.respond = async (url) => {
    if (String(url).endsWith("/ai/v1/models")) {
      return new Response("not found", { status: 404 });
    }
    return Response.json({
      result: [
        {
          name: "@cf/moonshotai/kimi-k2.7-code",
          task: { name: "Text Generation" },
        },
      ],
    });
  };
  assert.deepEqual(
    await discoverProviderModels(
      "account-a",
      {
        provider: "cloudflare_workers_ai",
        baseUrl: "https://api.cloudflare.com/client/v4/accounts/acct/ai/v1",
        model: "@cf/openai/gpt-oss-120b",
      },
      new AbortController().signal,
      "llm",
    ),
    ["@cf/moonshotai/kimi-k2.7-code"],
  );

  await saveProviderSetup(
    "account-a",
    "stt",
    {
      provider: "soniox",
      baseUrl: "https://api.soniox.com",
      model: "stt-rt-v5",
    },
    "soniox-key",
  );
  fixture.respond = async () =>
    Response.json({
      models: [{ id: "stt-rt-v5" }, { id: "stt-async-v4" }],
    });
  assert.deepEqual(
    await discoverProviderModels(
      "account-a",
      {
        provider: "soniox",
        baseUrl: "https://api.soniox.com",
        model: "stt-rt-v5",
      },
      new AbortController().signal,
      "stt",
    ),
    ["stt-async-v4", "stt-rt-v5"],
  );

  assert.deepEqual(
    parseSttProviderModels("mistral", {
      data: [
        { id: "voxtral-mini-2602" },
        { id: "voxtral-mini-tts-3-0" },
        {
          id: "mistral-stt-cap",
          audio_transcription_capabilities: { realtime: true },
        },
        {
          id: "voxtral-disabled",
          capabilities: { audio_transcription: false },
        },
      ],
    }),
    ["mistral-stt-cap", "voxtral-mini-2602"],
  );
  assert.deepEqual(
    parseSttProviderModels("cloudflare_workers_ai", {
      result: [
        { name: "@cf/deepgram/nova-3" },
        { name: "@cf/deepgram/flux" },
        { name: "@cf/openai/whisper" },
      ],
    }),
    ["@cf/deepgram/flux", "@cf/deepgram/nova-3"],
  );
  assert.deepEqual(
    parseSttProviderModels("together", [
      { id: "openai/whisper-large-v3", type: "transcribe" },
      { id: "distil-whisper/distil-large-v3", type: "audio" },
      { id: "hexgrad/Kokoro-82M", type: "audio" },
      { id: "vendor/text-to-speech-v1", type: "audio" },
      { id: "meta-llama/Llama-3.3-70B", type: "chat" },
    ]),
    ["distil-whisper/distil-large-v3", "openai/whisper-large-v3"],
  );
});

test("summaries block manual, automatic, and title requests without AI consent or after switching providers", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  await revokeAiDataSharingConsent();

  await assert.rejects(summarizeSession("note-1"), AiConsentRequiredError);
  await assert.rejects(
    summarizeSession("note-1", { automatic: true }),
    AiConsentRequiredError,
  );
  assert.equal(fixture.requests.length, 0);

  await grantAiDataSharingConsent(["stt:anarlog"]);
  await assert.rejects(summarizeSession("note-1"), AiConsentRequiredError);
  assert.equal(fixture.requests.length, 0);

  await grantAiDataSharingConsent(["llm:anarlog"]);
  await saveProviderConfig(
    "account-a",
    "llm",
    {
      ...defaultProviderConfig("llm", "anthropic"),
      model: "claude-sonnet-4-5",
    },
    "synthetic-key",
  );
  await assert.rejects(summarizeSession("note-1"), AiConsentRequiredError);
  assert.equal(fixture.requests.length, 0);

  await saveProviderConfig(
    "account-a",
    "llm",
    {
      ...defaultProviderConfig("llm", "azure_openai"),
      baseUrl: "https://first.openai.azure.com",
      model: "gpt-4o",
    },
    "synthetic-key",
  );
  await grantAiDataSharingConsent(["llm:azure_openai:first.openai.azure.com"]);
  await saveProviderConfig(
    "account-a",
    "llm",
    {
      ...defaultProviderConfig("llm", "azure_openai"),
      baseUrl: "https://second.openai.azure.com",
      model: "gpt-4o",
    },
    "synthetic-key",
  );
  await assert.rejects(summarizeSession("note-1"), AiConsentRequiredError);
  assert.equal(fixture.requests.length, 0);

  await saveProviderConfig(
    "account-a",
    "llm",
    {
      ...defaultProviderConfig("llm", "anthropic"),
      model: "claude-sonnet-4-5",
    },
    "synthetic-key",
  );
  await grantAiDataSharingConsent(["llm:anthropic"]);
  fixture.db.exec("UPDATE sessions SET title = '' WHERE id = 'note-1'");
  let finishEnhance;
  let enhanceSignal = null;
  fixture.respond = async (_url, options) => {
    enhanceSignal = options.signal;
    await new Promise((resolve, reject) => {
      options.signal.addEventListener(
        "abort",
        () => reject(new Error("Aborted")),
        { once: true },
      );
      finishEnhance = resolve;
    });
    return Response.json({
      content: [{ type: "text", text: "## Decisions\nApproved." }],
    });
  };
  const abortedSummary = summarizeSession("note-1");
  await new Promise(setImmediate);
  assert.equal(enhanceSignal?.aborted, false);
  await revokeAiDataSharingConsent(["llm:anthropic"]);
  assert.equal(enhanceSignal?.aborted, true);
  finishEnhance?.();
  await assert.rejects(abortedSummary, AiConsentRequiredError);
  assert.equal(fixture.requests.length, 1);
  assert.equal(
    fixture.db
      .prepare(
        "SELECT COUNT(*) AS count FROM session_documents WHERE session_id = 'note-1' AND kind = 'summary'",
      )
      .get().count,
    0,
  );

  await grantAiDataSharingConsent(["llm:anthropic"]);
  let titleSignal = null;
  let requestCount = 0;
  fixture.respond = async (_url, options) => {
    requestCount += 1;
    if (requestCount === 1) {
      return Response.json({
        content: [{ type: "text", text: "## Decisions\nApproved." }],
      });
    }
    titleSignal = options.signal;
    await revokeAiDataSharingConsent(["llm:anthropic"]);
    return Response.json({
      content: [{ type: "text", text: "Should not apply" }],
    });
  };
  await summarizeSession("note-1");
  assert.equal(titleSignal?.aborted, true);
  assert.equal(
    fixture.db.prepare("SELECT title FROM sessions WHERE id = 'note-1'").get()
      .title,
    "",
  );
  assert.match(
    fixture.db
      .prepare(
        "SELECT body FROM session_documents WHERE session_id = 'note-1' AND kind = 'summary'",
      )
      .get().body,
    /Approved\./,
  );
});

test("no-summary recording policy blocks automatic summary recovery after LLM consent while keeping manual summaries available", async () => {
  createNote();
  signedInWith({
    subscription_status: "active",
    entitlements: ["hyprnote_pro"],
  });
  insertTranscript(
    Array.from({ length: 30 }, (_, index) => `decision-${index}`),
  );
  fixture.db
    .prepare(
      `INSERT INTO session_attachments (id, session_id, source_type, source_id, metadata_json)
       VALUES ('session-audio:note-1', 'note-1', 'session_audio', 'primary', '{"transcript_status":"complete","skip_auto_summary":true}')`,
    )
    .run();

  const job = pendingSummaryStatement("note-1");
  fixture.db.prepare(job.sql).run(...job.params);
  assert.equal(
    fixture.db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(`${PENDING_SUMMARY_PREFIX}note-1`),
    undefined,
  );

  fixture.db
    .prepare("INSERT INTO app_settings (id, value_json) VALUES (?, ?)")
    .run(`${PENDING_SUMMARY_PREFIX}note-1`, '{"generation":"stale"}');
  await queryClient.fetchQuery(summaryRecoveryOptions("note-1"));
  await summarizeSession("note-1", { automatic: true });
  assert.equal(fixture.requests.length, 0);
  assert.equal(summaryCount(), 0);

  await summarizeSession("note-1");
  assert.equal(fixture.requests.length, 1);
  assert.equal(summaryCount(), 1);
});
