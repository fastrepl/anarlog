import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const sourceRoot = new URL("../", import.meta.url);
// The installed @sentry/react-native, whose global error handlers and Sentry
// core client the reports below go through.
const sentryReactNative = pathToFileURL(
  createRequire(new URL("../../package.json", import.meta.url)).resolve(
    "@sentry/react-native",
  ),
).href;
const fixture = (globalThis.errorReportingFixture = {
  storage: new Map(),
  readError: null,
  starts: 0,
  analytics: [],
  heldReads: new Map(),
  envelopes: [],
  rejectionTracker: null,
});
let globalErrorHandler = () => {};
globalThis.ErrorUtils = {
  getGlobalHandler: () => globalErrorHandler,
  setGlobalHandler: (handler) => {
    globalErrorHandler = handler;
  },
};
globalThis.HermesInternal = {
  hasPromise: () => true,
  enablePromiseRejectionTracker: (options) => {
    fixture.rejectionTracker = options;
  },
};
const mocks = {
  "@react-native-async-storage/async-storage": `const f = globalThis.errorReportingFixture;
    export default {
      getItem: async (key) => {
        if (f.readError) throw f.readError;
        await f.heldReads.get(key);
        return f.storage.get(key) ?? null;
      },
      setItem: async (key, value) => { f.storage.set(key, value); },
      removeItem: async (key) => { f.storage.delete(key); },
    };`,
  "@sentry/react-native": `import * as core from "@sentry/core";
    import { reactNativeErrorHandlersIntegration } from ${JSON.stringify(new URL("integrations/reactnativeerrorhandlers.js", sentryReactNative).href)};
    const f = globalThis.errorReportingFixture;
    export const { getClient, withScope, captureException, captureEvent, addBreadcrumb, setUser } = core;
    export function init(options) {
      f.starts++;
      const client = new core.ServerRuntimeClient({
        ...options,
        integrations: core.getIntegrationsToSetup({
          ...options,
          defaultIntegrations: [reactNativeErrorHandlersIntegration()],
        }),
        stackParser: core.createStackParser(core.nodeStackLineParser()),
        transport: (transportOptions) => core.createTransport(transportOptions, async ({ body }) => {
          f.envelopes.push(body);
          return { statusCode: 200 };
        }),
      });
      core.setCurrentClient(client);
      client.init();
    }
    export async function close() { await core.getClient()?.close(); }`,
  "@/lib/env": `export const env = { sentryDsn: 'https://synthetic@sentry.test/1', appVariant: 'stable', posthogApiKey: 'synthetic-analytics-key', posthogHost: 'https://analytics.test' };`,
  "expo-constants": `export default { expoConfig: { version: 'test' } };`,
  "react-native": `export const Platform = { OS: 'ios' }; export const AppState = { currentState: 'active', addEventListener: () => ({ remove() {} }) };`,
  "expo-crypto": `export { randomUUID } from 'node:crypto';`,
};
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@sentry/core")
      return next(specifier, { ...context, parentURL: sentryReactNative });
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(new URL(".", sentryReactNative).href)
    ) {
      // Metro-style imports without extensions; the React Native library
      // table needs Metro's require and none of it is used here.
      if (specifier.endsWith("/rnlibraries"))
        return {
          url: "data:text/javascript,export const ReactNativeLibraries = {};",
          shortCircuit: true,
        };
      return {
        url: new URL(`${specifier}.js`, context.parentURL).href,
        shortCircuit: true,
      };
    }
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/")) {
      const url = new URL(`${specifier.slice(2)}.ts`, sourceRoot);
      // A relaunched module gets its own copy of the app modules it loads.
      url.search = new URL(context.parentURL).search;
      return { url: url.href, shortCircuit: true };
    }
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(sourceRoot.href)
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});
globalThis.fetch = async (_url, options) => {
  fixture.analytics.push(JSON.parse(options.body));
  return new Response(null, { status: 200 });
};
const Sentry = await import("@sentry/react-native");
const { parseEnvelope } = await import("@sentry/core");
const PRIVACY_KEY = "anarlog:device-privacy";
const IDENTITY_KEY = "anarlog:analytics:identity";
const SHARING_ON = JSON.stringify({ analytics: true, errorReports: true });
const UUID =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

let app;
async function launch(name) {
  globalThis.__DEV__ = false;
  await Sentry.close();
  fixture.analytics.length = 0;
  const load = (path) =>
    import(new URL(`${path}?launch=${name}`, import.meta.url).href);
  const [analytics, errorReporting, privacy] = await Promise.all([
    load("./analytics.ts"),
    load("./error-reporting.ts"),
    load("../settings/privacy-store.ts"),
  ]);
  await errorReporting.initializeErrorReporting();
  app = { ...analytics, ...errorReporting, ...privacy };
  return app;
}

// Reports an operational error, or captures the given event, and returns the
// event the Sentry transport sent. Each operational error gets its own
// operation so repeat reports are not held back.
let syntheticReports = 0;
async function report(event) {
  fixture.envelopes.length = 0;
  if (event) Sentry.captureEvent(event);
  else
    app.captureOperationalError(new Error("Synthetic failure"), {
      operation: `synthetic_${++syntheticReports}`,
    });
  return transported();
}

async function transported() {
  return (await transportedEvents())[0] ?? null;
}

async function transportedEvents() {
  await new Promise(setImmediate);
  await Sentry.getClient()?.flush(2_000);
  return fixture.envelopes
    .flatMap((body) => parseEnvelope(body)[1])
    .filter(([header]) => header.type === "event")
    .map(([, event]) => event);
}

async function sentEvent(event) {
  for (let attempt = 0; attempt < 100; attempt++) {
    const match = fixture.analytics.find(
      (candidate) => candidate.event === event,
    );
    if (match) return match.properties;
    await new Promise(setImmediate);
  }
  assert.fail(`${event} was not sent`);
}

test("error reporting starts once a failed privacy read recovers", async () => {
  globalThis.__DEV__ = false;
  fixture.storage.set(
    "anarlog:device-privacy",
    JSON.stringify({ analytics: true, errorReports: true }),
  );
  fixture.readError = new Error("storage unavailable");
  const { initializeErrorReporting } = await import("./error-reporting.ts");
  const { loadPrivacyPreferences } =
    await import("../settings/privacy-store.ts");

  await initializeErrorReporting();
  assert.equal(fixture.starts, 0);

  fixture.readError = null;
  await loadPrivacyPreferences();
  await new Promise(setImmediate);
  assert.equal(fixture.starts, 1);
});

test("error reports carry the PostHog distinct id, and no account until auth restore confirms it", async () => {
  const [accountA, accountB] = [randomUUID(), randomUUID()];
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  fixture.storage.set(
    IDENTITY_KEY,
    JSON.stringify({
      anonymousId: randomUUID(),
      linkedUserId: accountA,
      accountUserId: accountA,
    }),
  );
  const app = await launch("identity");

  app.captureAnalytics("before_restore");
  assert.equal((await sentEvent("before_restore")).distinct_id, accountA);
  assert.equal((await report()).user, undefined);

  for (const [step, userId] of [
    ["restored", accountA],
    ["switched", accountB],
    ["signed_out", null],
  ]) {
    app.identifyAnalytics(userId);
    app.captureAnalytics(step);
    const distinctId = (await sentEvent(step)).distinct_id;
    if (userId) assert.equal(distinctId, userId);
    assert.deepEqual((await report()).user, { id: distinctId }, step);
  }
});

test("a report in flight drops its user when analytics are turned off or the account changes first", async () => {
  const [accountA, accountB] = [randomUUID(), randomUUID()];
  for (const [step, change] of [
    ["analytics_off", (app) => app.setPrivacyPreference("analytics", false)],
    ["signed_out", (app) => app.identifyAnalytics(null)],
    ["switched", (app) => app.identifyAnalytics(accountB)],
  ]) {
    fixture.storage.set(PRIVACY_KEY, SHARING_ON);
    const app = await launch(`in-flight-${step}`);
    let release;
    fixture.heldReads.set(
      IDENTITY_KEY,
      new Promise((resolve) => (release = resolve)),
    );
    app.identifyAnalytics(accountA);
    const sending = report();
    await change(app);
    fixture.heldReads.delete(IDENTITY_KEY);
    release();
    assert.equal((await sending).user, undefined, step);
  }
});

test("a stored or restored id that is not a UUID never reaches PostHog or Sentry", async () => {
  const email = "person@example.com";
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  fixture.storage.set(
    IDENTITY_KEY,
    JSON.stringify({
      anonymousId: email,
      linkedUserId: null,
      accountUserId: email,
    }),
  );
  const app = await launch("invalid-ids");

  app.captureAnalytics("invalid_before_restore");
  app.identifyAnalytics(email);
  app.captureAnalytics("invalid_after_restore");
  await sentEvent("invalid_before_restore");
  const after = await sentEvent("invalid_after_restore");
  const event = await report();

  assert.match(after.distinct_id, UUID);
  assert.deepEqual(event.user, { id: after.distinct_id });
  assert.doesNotMatch(
    JSON.stringify([fixture.analytics, event]),
    /example\.com/,
  );
});

test("error reports keep only Expo's bundle names as file names in every stack and debug image", async () => {
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  await launch("file-names");
  const devicePath =
    "/private/var/mobile/Containers/Data/Application/0A1B/Documents/board-review.m4a";
  const frames = () => [
    { filename: "app:///main.jsbundle", function: "saveNote", lineno: 1 },
    {
      filename: "app:///index.android.bundle",
      function: "loadNote",
      lineno: 2,
    },
    { filename: "app:///board-review.pdf", lineno: 3 },
    { filename: devicePath, abs_path: devicePath, lineno: 4 },
  ];
  const debugId = randomUUID();
  const event = await report({
    exception: {
      values: [
        {
          type: "Error",
          value: "Synthetic failure",
          stacktrace: { frames: frames() },
        },
      ],
    },
    threads: { values: [{ id: 1, stacktrace: { frames: frames() } }] },
    debug_meta: {
      images: [
        {
          type: "sourcemap",
          code_file: "app:///main.jsbundle",
          debug_id: debugId,
        },
        {
          type: "sourcemap",
          code_file: "app:///board-review.pdf",
          debug_id: randomUUID(),
        },
        { type: "sourcemap", code_file: devicePath, debug_id: randomUUID() },
        {
          type: "sourcemap",
          code_file: "app:///index.android.bundle",
          debug_id: devicePath,
        },
      ],
    },
  });

  const filenames = ({ stacktrace }) =>
    stacktrace.frames.map((frame) => frame.filename);
  const bundles = [
    "app:///main.jsbundle",
    "app:///index.android.bundle",
    "source",
    "source",
  ];
  assert.deepEqual(filenames(event.exception.values[0]), bundles);
  assert.deepEqual(filenames(event.threads.values[0]), bundles);
  assert.deepEqual(event.debug_meta.images, [
    { type: "sourcemap", code_file: "app:///main.jsbundle", debug_id: debugId },
  ]);
  assert.doesNotMatch(JSON.stringify(event), /board-review|Containers/);
});

test("a malformed, empty or mistyped privacy record keeps usage data off until the user chooses again", async () => {
  const records = [
    '{"analytics":false,',
    "null",
    "",
    '{"analytics":"false","errorReports":"false"}',
  ];
  for (const [index, record] of records.entries()) {
    fixture.storage.set(PRIVACY_KEY, record);
    let app;
    for (const restart of [1, 2]) {
      app = await launch(`malformed-privacy-${index}-${restart}`);
      app.identifyAnalytics(null);
      app.captureAnalytics("malformed_privacy_opened");
      assert.equal(await report(), null, record);
      await new Promise(setImmediate);
      assert.deepEqual(fixture.analytics, [], record);
    }

    const starts = fixture.starts;
    await app.setPrivacyPreference("errorReports", true);
    for (let tick = 0; fixture.starts === starts && tick < 100; tick++) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    app.captureAnalytics("error_reports_chosen");
    assert.equal((await report()).user, undefined, record);
    assert.deepEqual(fixture.analytics, [], record);
  }
});

test("an error captured under one account never goes out with the next account's id", async () => {
  const [accountA, accountB] = [randomUUID(), randomUUID()];
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  const app = await launch("captured-under-a");
  app.identifyAnalytics(accountA);
  app.captureAnalytics("captured_under_a");
  assert.equal((await sentEvent("captured_under_a")).distinct_id, accountA);
  let release;
  const processing = new Promise((resolve) => (release = resolve));
  Sentry.getClient().addEventProcessor(async (event) => {
    await processing;
    return event;
  });

  const sending = report();
  app.identifyAnalytics(accountB);
  release();
  const event = await sending;

  assert.equal(event.user, undefined);
  assert.doesNotMatch(
    fixture.envelopes.join("\n"),
    new RegExp(`${accountA}|${accountB}`),
  );
});

test("a global JS error carries only the id of the identity it was raised under", async () => {
  const [accountA, accountB] = [randomUUID(), randomUUID()];
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  await launch("global-errors");
  app.identifyAnalytics(accountA);
  app.captureAnalytics("global_errors_signed_in");
  assert.equal(
    (await sentEvent("global_errors_signed_in")).distinct_id,
    accountA,
  );
  const client = Sentry.getClient();
  const buildEvent = client.eventFromException.bind(client);
  // React Native's handler builds the event before it captures it; hold that
  // step so a change can land in between.
  const raise = async (whileBuilding = () => {}) => {
    fixture.envelopes.length = 0;
    let built;
    const building = new Promise((resolve) => (built = resolve));
    client.eventFromException = (...args) =>
      building.then(() => buildEvent(...args));
    ErrorUtils.getGlobalHandler()(new Error("Synthetic global failure"), false);
    await whileBuilding();
    built();
    return transported();
  };

  assert.deepEqual((await raise()).user, { id: accountA });

  const switched = await raise(() => app.identifyAnalytics(accountB));
  assert.equal(switched.user, undefined);
  assert.doesNotMatch(
    fixture.envelopes.join("\n"),
    new RegExp(`${accountA}|${accountB}`),
  );

  await app.setPrivacyPreference("analytics", false);
  const optedIn = await raise(() =>
    app.setPrivacyPreference("analytics", true),
  );
  assert.equal(optedIn.user, undefined);

  fixture.envelopes.length = 0;
  fixture.rejectionTracker.onUnhandled(0, new Error("Synthetic rejection"));
  assert.equal((await transported()).user, undefined);
});

test("an error object raised again, or captured another way first, never takes a later identity", async () => {
  const [accountA, accountB] = [randomUUID(), randomUUID()];
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  await launch("reused-errors");
  app.identifyAnalytics(accountA);
  app.captureAnalytics("reused_errors_signed_in");
  assert.equal(
    (await sentEvent("reused_errors_signed_in")).distinct_id,
    accountA,
  );
  let processing = Promise.resolve();
  Sentry.getClient().addEventProcessor(async (event) => {
    await processing;
    return event;
  });
  const hold = () => {
    fixture.envelopes.length = 0;
    let release;
    processing = new Promise((resolve) => (release = resolve));
    return release;
  };
  const raise = (error) => ErrorUtils.getGlobalHandler()(error, false);

  hold()();
  raise(new Error("Synthetic global failure"));
  assert.deepEqual((await transported()).user, { id: accountA });

  const reused = new Error("Synthetic reused failure");
  let release = hold();
  raise(reused);
  await new Promise(setImmediate);
  app.identifyAnalytics(accountB);
  raise(reused);
  release();
  const reraised = await transportedEvents();
  assert.ok(reraised.length > 0);
  assert.deepEqual(
    reraised.map((event) => event.user),
    reraised.map(() => undefined),
  );
  assert.doesNotMatch(
    fixture.envelopes.join("\n"),
    new RegExp(`${accountA}|${accountB}`),
  );

  await app.setPrivacyPreference("analytics", false);
  const rejected = new Error("Synthetic rejected failure");
  release = hold();
  fixture.rejectionTracker.onUnhandled(1, rejected);
  await new Promise(setImmediate);
  await app.setPrivacyPreference("analytics", true);
  raise(rejected);
  release();
  const rejection = (await transportedEvents()).find(
    (event) =>
      event.exception.values[0].mechanism.type === "onunhandledrejection",
  );
  assert.equal(rejection.user, undefined);

  const direct = new Error("Synthetic directly captured failure");
  release = hold();
  Sentry.captureException(direct);
  await new Promise(setImmediate);
  app.identifyAnalytics(accountA);
  raise(direct);
  release();
  const directEvents = await transportedEvents();
  assert.ok(directEvents.length > 0);
  assert.deepEqual(
    directEvents.map((event) => event.user),
    directEvents.map(() => undefined),
  );

  const manual = new Error("Synthetic manually captured failure");
  const built = await Sentry.getClient().eventFromException(manual, {});
  release = hold();
  Sentry.captureEvent(built, { originalException: manual });
  await new Promise(setImmediate);
  app.identifyAnalytics(accountB);
  raise(manual);
  release();
  const manualEvents = await transportedEvents();
  assert.ok(manualEvents.length > 0);
  assert.deepEqual(
    manualEvents.map((event) => event.user),
    manualEvents.map(() => undefined),
  );
  assert.doesNotMatch(
    fixture.envelopes.join("\n"),
    new RegExp(`${accountA}|${accountB}`),
  );
});

test("a global error gets no user when the SDK builds its event after the handler returns", async () => {
  const accountA = randomUUID();
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  // React Native's handler installs on the first Sentry init, so it must be in
  // place before the stub that wraps it.
  await launch("deferred-global-errors-primed");
  const previous = ErrorUtils.getGlobalHandler();
  try {
    // A handler that, unlike React Native 8.20.0, waits before it builds the
    // event.
    ErrorUtils.setGlobalHandler((error) =>
      setImmediate(async () => {
        const client = Sentry.getClient();
        const hint = { originalException: error };
        client.captureEvent(await client.eventFromException(error, hint), hint);
      }),
    );
    await launch("deferred-global-errors");
    app.identifyAnalytics(accountA);
    app.captureAnalytics("deferred_global_errors_signed_in");
    assert.equal(
      (await sentEvent("deferred_global_errors_signed_in")).distinct_id,
      accountA,
    );

    fixture.envelopes.length = 0;
    ErrorUtils.getGlobalHandler()(
      new Error("Synthetic deferred failure"),
      false,
    );
    await new Promise(setImmediate);
    const event = await transported();
    assert.ok(event);
    assert.equal(event.user, undefined);
  } finally {
    ErrorUtils.setGlobalHandler(previous);
  }
});

test("a global error marks only the handler's own event, and only for an error object", async () => {
  const accountA = randomUUID();
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  await launch("marked-global-errors");
  app.identifyAnalytics(accountA);
  app.captureAnalytics("marked_global_errors_signed_in");
  assert.equal(
    (await sentEvent("marked_global_errors_signed_in")).distinct_id,
    accountA,
  );
  const client = Sentry.getClient();
  const users = async (error) => {
    fixture.envelopes.length = 0;
    ErrorUtils.getGlobalHandler()(error, false);
    return (await transportedEvents()).map((event) => event.user);
  };

  assert.equal(Object.hasOwn(client, "eventFromException"), false);
  assert.deepEqual(await users(new Error("Synthetic global failure")), [
    { id: accountA },
  ]);
  assert.equal(Object.hasOwn(client, "eventFromException"), false);

  const nested = new Error("Synthetic nested failure");
  Object.defineProperty(nested, "componentStack", {
    get: () => {
      Sentry.captureException(nested);
      return undefined;
    },
  });
  assert.deepEqual(await users(nested), [undefined]);
  assert.deepEqual(await users("Synthetic string failure"), [undefined]);
});

test("a failure repeated by a poll or retry loop reports once per operation and code every ten minutes", async () => {
  fixture.storage.set(PRIVACY_KEY, SHARING_ON);
  await launch("repeated-failures");
  const start = Date.now();
  const reportedAt = async (now, failures) => {
    fixture.envelopes.length = 0;
    const realNow = Date.now;
    Date.now = () => now;
    try {
      for (const [operation, code] of failures) {
        app.captureOperationalError(
          Object.assign(new Error("Synthetic poll failure"), { code }),
          { operation },
        );
      }
    } finally {
      Date.now = realNow;
    }
    return (await transportedEvents()).map((event) => [
      event.tags["anarlog.operation"],
      event.tags["error.code"],
    ]);
  };
  const poll = ["synthetic_poll", "unavailable"];
  const otherCode = ["synthetic_poll", "invalid_response"];
  const otherOperation = ["synthetic_retry", "unavailable"];

  assert.deepEqual(
    await reportedAt(start, [poll, poll, otherCode, otherOperation, poll]),
    [poll, otherCode, otherOperation],
  );
  assert.deepEqual(await reportedAt(start + 9 * 60_000, [poll]), []);
  assert.deepEqual(await reportedAt(start + 10 * 60_000, [poll, poll]), [poll]);
});
