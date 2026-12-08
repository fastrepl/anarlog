import assert from "node:assert/strict";
import test from "node:test";

import {
  errorReportingUser,
  normalizeOperationalError,
  operationalErrorMetadata,
  sanitizeMobileErrorEvent,
} from "./error-sanitization.ts";

test("removes user content while preserving safe diagnostics", () => {
  const event = sanitizeMobileErrorEvent({
    platform: "javascript",
    tags: { "anarlog.operation": "session_save" },
    user: {
      id: "user-1",
      email: "private@example.com",
      ip_address: "127.0.0.1",
    },
    request: {
      method: "POST",
      url: "https://api.anarlog.so/stt/listen?token=secret#selection",
      headers: { authorization: "Bearer secret" },
      data: { transcript: "private transcript" },
    },
    extra: { note: "private note" },
    message: "private note",
    logentry: { message: "private note" },
    exception: {
      values: [
        {
          type: "Error",
          value: "private note",
          mechanism: { data: { token: "secret" }, type: "generic" },
          module: "/Users/alice/private.ts",
          stacktrace: {
            frames: [
              {
                filename: "https://anarlog.so/app?token=secret",
                function: "saveSession",
                lineno: 42,
                vars: { transcript: "private transcript" },
              },
            ],
          },
        },
      ],
    },
    breadcrumbs: [
      {
        category: "anarlog.operation",
        message: "auth_session_restore",
        data: {
          outcome: "persisted_fallback",
          email: "private@example.com",
        },
      },
      {
        category: "console",
        message: "private note",
        data: { arguments: ["private note"] },
      },
      {
        category: "navigation",
        data: {
          from: "anarlog://note/123?token=secret",
          to: "https://anarlog.so/app/?share=secret",
        },
      },
    ],
  });

  assert.equal(event.user, undefined);
  assert.equal(event.request, undefined);
  assert.equal(event.extra, undefined);
  assert.equal(event.message, "session_save failed");
  assert.equal(event.logentry, undefined);
  assert.equal(event.exception?.values?.[0]?.value, "session_save failed");
  assert.equal(event.exception?.values?.[0]?.mechanism?.data, undefined);
  assert.equal(event.exception?.values?.[0]?.module, undefined);
  assert.deepEqual(event.exception?.values?.[0]?.stacktrace, {
    frames: [
      {
        colno: undefined,
        filename: "source",
        function: "saveSession",
        in_app: undefined,
        lineno: 42,
      },
    ],
  });
  assert.deepEqual(event.breadcrumbs, [
    {
      category: "anarlog.operation",
      level: undefined,
      message: "auth_session_restore",
      timestamp: undefined,
      type: undefined,
    },
    {
      category: "console",
      level: undefined,
      timestamp: undefined,
      type: undefined,
    },
    {
      category: "navigation",
      level: undefined,
      timestamp: undefined,
      type: undefined,
    },
  ]);
});

test("normalizes messages without copying source paths", () => {
  const source = Object.assign(new Error("private@example.com token=secret"), {
    code: "refresh_token_not_found",
    stage: "auth_bootstrap",
    status: 401,
  });
  source.stack = [
    "Error: private@example.com token=secret",
    "    at restoreSession (auth.ts:42:3)",
  ].join("\n");

  const normalized = normalizeOperationalError(source, "auth_session_restore");

  assert.equal(normalized.message, "auth_session_restore failed");
  assert.equal(normalized.stack?.includes("private@example.com"), false);
  assert.equal(normalized.stack?.includes("auth.ts:42:3"), false);
  assert.deepEqual(operationalErrorMetadata(source), {
    type: "Error",
    code: "refresh_token_not_found",
    stage: "auth_bootstrap",
    status: 401,
  });
});

test("keeps app bundle frames for source maps but no device paths", () => {
  const event = sanitizeMobileErrorEvent({
    exception: {
      values: [
        {
          type: "Error",
          stacktrace: {
            frames: [
              {
                filename: "app:///index.android.bundle",
                function: "saveSession",
                lineno: 1,
                colno: 2,
              },
              {
                filename:
                  "/private/var/containers/Bundle/Application/0A1B/Anarlog.app/main.jsbundle",
                function: "loadSession",
                lineno: 3,
              },
            ],
          },
        },
      ],
    },
  });

  assert.deepEqual(event.exception?.values?.[0]?.stacktrace?.frames, [
    {
      colno: 2,
      filename: "app:///index.android.bundle",
      function: "saveSession",
      in_app: undefined,
      lineno: 1,
    },
    {
      colno: undefined,
      filename: "source",
      function: "loadSession",
      in_app: undefined,
      lineno: 3,
    },
  ]);
});

test("links reports to the PostHog distinct id only while analytics are allowed", async () => {
  const installId = async () => "8b0f1c52-6f0e-4f3a-9c43-2d9a8a7d6e10";
  const account = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";

  assert.equal(await errorReportingUser(false, account, installId), undefined);
  assert.deepEqual(await errorReportingUser(true, account, installId), {
    id: account,
  });
  assert.deepEqual(await errorReportingUser(true, null, installId), {
    id: "8b0f1c52-6f0e-4f3a-9c43-2d9a8a7d6e10",
  });
});
