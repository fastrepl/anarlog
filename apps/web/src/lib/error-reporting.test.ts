import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";

import { refreshCookieConsent } from "./cookie-consent.ts";
import {
  createErrorEventFilter,
  operationalErrorMetadata,
  sanitizeErrorEvent,
  sendOnlyWithAnalyticsConsent,
  startWithAnalyticsConsent,
} from "./error-reporting.ts";

function setPageOrigin(t: TestContext, origin: string) {
  Object.defineProperty(globalThis, "location", {
    value: { origin },
    configurable: true,
  });
  t.after(() => {
    delete (globalThis as { location?: unknown }).location;
  });
}

test("extracts only privacy-safe operational diagnostics", () => {
  assert.deepEqual(
    operationalErrorMetadata({
      name: "ApiError",
      code: "subscription_required",
      stage: "billing_check",
      statusCode: 403,
      message: "private@example.com",
    }),
    {
      type: "ApiError",
      code: "subscription_required",
      stage: "billing_check",
      status: 403,
    },
  );
  assert.deepEqual(
    operationalErrorMetadata({
      code: "private email@example.com",
      stage: "billing check",
      status: 999,
    }),
    {
      type: "Error",
      code: undefined,
      stage: undefined,
      status: undefined,
    },
  );
});

test("removes private error content while preserving exception diagnostics", (t) => {
  setPageOrigin(t, "https://anarlog.so");
  const event = sanitizeErrorEvent({
    type: undefined,
    message: "private note",
    logentry: { message: "token=secret" },
    exception: {
      values: [
        {
          type: "RouteError",
          value: "private note content",
          mechanism: {
            type: "generic",
            handled: false,
            data: { token: "secret" },
          },
          module: "/Users/alice/private.ts",
          stacktrace: {
            frames: [
              {
                filename: "https://anarlog.so/app?token=secret",
                function: "saveSession",
                lineno: 42,
                vars: { transcript: "private transcript" },
              },
              {
                filename: "https://anarlog.so/assets/index-CZFQysld.js",
                function: "render",
                lineno: 1,
                colno: 512,
              },
            ],
          },
        },
      ],
    },
    debug_meta: {
      images: [
        {
          type: "sourcemap",
          code_file: "https://anarlog.so/assets/index-CZFQysld.js",
          debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
        },
        {
          type: "sourcemap",
          code_file: "https://anarlog.so/app?token=secret",
          debug_id: "11111111-2222-4333-8444-555555555555",
        },
      ],
    },
    extra: { transcript: "private transcript" },
    user: { id: "user-1", email: "private@example.com" },
    request: { method: "POST", url: "https://example.com/app/note-1?token=x" },
    contexts: { private: { type: "private", content: "patient note" } },
    tags: {
      "anarlog.operation": "session_save",
      "anarlog.note_id": "note-1",
    },
  });

  assert.equal(event.message, undefined);
  assert.equal(event.logentry, undefined);
  assert.equal(event.extra, undefined);
  assert.equal(event.user, undefined);
  assert.equal(event.request, undefined);
  assert.equal(event.contexts, undefined);
  assert.deepEqual(event.tags, { "anarlog.operation": "session_save" });
  assert.deepEqual(event.exception?.values, [
    {
      type: "RouteError",
      value: "RouteError captured",
      mechanism: { type: "generic", handled: false },
      stacktrace: {
        frames: [
          {
            colno: undefined,
            filename: "source",
            function: "saveSession",
            in_app: undefined,
            lineno: 42,
          },
          {
            colno: 512,
            filename: "https://anarlog.so/assets/index-CZFQysld.js",
            function: "render",
            in_app: undefined,
            lineno: 1,
          },
        ],
      },
    },
  ]);
  assert.deepEqual(event.debug_meta?.images, [
    {
      type: "sourcemap",
      code_file: "https://anarlog.so/assets/index-CZFQysld.js",
      debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
    },
  ]);
});

test("keeps bundle frames only from the page's own origin", (t) => {
  setPageOrigin(t, "https://anarlog.so");
  const event = sanitizeErrorEvent({
    type: undefined,
    exception: {
      values: [
        {
          type: "Error",
          stacktrace: {
            frames: [
              {
                filename: "https://tenant.example/assets/report.js",
                lineno: 3,
              },
            ],
          },
        },
      ],
    },
    debug_meta: {
      images: [
        {
          type: "sourcemap",
          code_file: "https://tenant.example/assets/report.js",
          debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
        },
      ],
    },
  });

  assert.equal(
    event.exception?.values?.[0]?.stacktrace?.frames?.[0]?.filename,
    "source",
  );
  assert.deepEqual(event.debug_meta?.images, []);
});

test("a malformed bundle URL becomes source instead of throwing", (t) => {
  setPageOrigin(t, "https://anarlog.so");
  const malformed = "https://anarlog.so:99999/assets/app.js";
  const event = sanitizeErrorEvent({
    type: undefined,
    exception: {
      values: [
        {
          type: "Error",
          stacktrace: { frames: [{ filename: malformed, lineno: 3 }] },
        },
      ],
    },
    debug_meta: {
      images: [
        {
          type: "sourcemap",
          code_file: malformed,
          debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
        },
      ],
    },
  });

  assert.equal(
    event.exception?.values?.[0]?.stacktrace?.frames?.[0]?.filename,
    "source",
  );
  assert.deepEqual(event.debug_meta?.images, []);
});

test("browser Sentry starts only with analytics consent and withdrawal stops it before reloading", (t) => {
  let cookie = "";
  let reloads = 0;
  const consent = (categories: string[]) =>
    `anlg_cookie_consent=${encodeURIComponent(JSON.stringify({ categories }))}`;
  const globals = [
    [
      "window",
      Object.assign(new EventTarget(), {
        location: { reload: () => (reloads += 1) },
      }),
    ],
    [
      "document",
      Object.defineProperty(new EventTarget(), "cookie", { get: () => cookie }),
    ],
    ["BroadcastChannel", undefined],
  ] as const;
  for (const [key, value] of globals) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    });
  }

  const calls: string[] = [];
  t.after(
    startWithAnalyticsConsent(
      () => calls.push("start"),
      () => calls.push(`stop after ${reloads} reloads`),
    ),
  );
  assert.deepEqual(calls, []);

  cookie = consent(["necessary"]);
  refreshCookieConsent();
  cookie = consent(["necessary", "marketing"]);
  refreshCookieConsent();
  assert.deepEqual(calls, []);
  assert.equal(reloads, 0);

  cookie = consent(["necessary", "analytics"]);
  refreshCookieConsent();
  cookie = consent(["necessary", "analytics", "marketing"]);
  refreshCookieConsent();
  assert.deepEqual(calls, ["start"]);
  assert.equal(reloads, 0);

  cookie = consent(["necessary"]);
  refreshCookieConsent();
  assert.deepEqual(calls, ["start", "stop after 0 reloads"]);
  assert.equal(reloads, 1);
});

test("the browser transport drops envelopes once the cookie withdraws analytics, before any sync", async (t) => {
  let cookie = `anlg_cookie_consent=${encodeURIComponent(
    JSON.stringify({ categories: ["necessary", "analytics"] }),
  )}`;
  const previous = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: Object.defineProperty({}, "cookie", { get: () => cookie }),
  });
  t.after(() => {
    if (previous) Object.defineProperty(globalThis, "document", previous);
    else Reflect.deleteProperty(globalThis, "document");
  });

  const sent: unknown[] = [];
  const transport = sendOnlyWithAnalyticsConsent({
    send: async (envelope) => {
      sent.push(envelope);
      return {};
    },
    flush: async () => true,
  });
  const error = [{}, [[{ type: "event" }, {}]]] as const;
  const session = [{}, [[{ type: "session" }, {}]]] as const;

  await transport.send(error as never);
  assert.equal(sent.length, 1);

  cookie = `anlg_cookie_consent=${encodeURIComponent(
    JSON.stringify({ categories: ["necessary"] }),
  )}`;
  await transport.send(error as never);
  await transport.send(session as never);
  assert.equal(sent.length, 1);
});

test("reports one grouped signal for repeated stackless promise rejections", () => {
  const filter = createErrorEventFilter();
  const event = () => ({
    type: undefined,
    exception: {
      values: [
        {
          type: "UnhandledRejection",
          value: "private rejection value",
          mechanism: {
            type: "auto.browser.global_handlers.onunhandledrejection",
            handled: false,
          },
        },
      ],
    },
  });

  const first = filter(event());
  assert.deepEqual(first?.fingerprint, [
    "web",
    "stackless-unhandled-rejection",
  ]);
  assert.equal(first?.tags?.["error.type"], "stackless_unhandled_rejection");
  assert.equal(filter(event()), null);
});

test("drops user-caused provider failures without inspecting breadcrumbs", () => {
  const filter = createErrorEventFilter();
  assert.equal(
    filter({
      type: undefined,
      exception: {
        values: [{ type: "ProviderError", value: "insufficient_quota" }],
      },
    }),
    null,
  );
  assert.notEqual(
    filter({
      type: undefined,
      exception: { values: [{ type: "RouteError", value: "socket hang up" }] },
      breadcrumbs: [{ message: "quota exceeded" }],
    }),
    null,
  );
});

test("does not rate-limit promise rejections with stack traces", () => {
  const filter = createErrorEventFilter();
  const event = () => ({
    type: undefined,
    exception: {
      values: [
        {
          type: "UnhandledRejection",
          value: "private rejection value",
          mechanism: {
            type: "auto.browser.global_handlers.onunhandledrejection",
            handled: false,
          },
          stacktrace: { frames: [{ filename: "app.ts" }] },
        },
      ],
    },
  });

  assert.notEqual(filter(event()), null);
  assert.notEqual(filter(event()), null);
});
