import assert from "node:assert/strict";
import test from "node:test";

import { sanitizeServerErrorEvent } from "./instrument.server-sanitization.mjs";

test("removes private server stack details", () => {
  const event = sanitizeServerErrorEvent({
    tags: {
      "anarlog.operation": "session_save",
      "http.response.status_code": 503,
      "anarlog.note_id": "note-1",
    },
    exception: {
      values: [
        {
          type: "RouteError",
          value: "private note content",
          module: "/Users/alice/private.ts",
          mechanism: {
            type: "generic",
            handled: false,
            data: { token: "secret" },
          },
          stacktrace: {
            frames: [
              {
                filename: "/Users/alice/private.ts",
                function: "saveSession",
                lineno: 42,
                vars: { transcript: "private transcript" },
              },
              {
                filename: "/var/task/chunks/build/server.mjs",
                function: "handler",
                lineno: 7,
                colno: 21,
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
          code_file: "/var/task/chunks/build/server.mjs",
          debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
        },
        {
          type: "sourcemap",
          code_file: "/Users/alice/private.ts",
          debug_id: "11111111-2222-4333-8444-555555555555",
        },
      ],
    },
  });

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
            colno: 21,
            filename: "/var/task/chunks/build/server.mjs",
            function: "handler",
            in_app: undefined,
            lineno: 7,
          },
        ],
      },
    },
  ]);
  assert.deepEqual(event.debug_meta?.images, [
    {
      type: "sourcemap",
      code_file: "/var/task/chunks/build/server.mjs",
      debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
    },
  ]);
  assert.deepEqual(event.tags, {
    "anarlog.operation": "session_save",
    "http.response.status_code": 503,
  });
});

test("keeps deployed paths only under the function root", () => {
  const event = sanitizeServerErrorEvent({
    exception: {
      values: [
        {
          type: "Error",
          stacktrace: {
            frames: [
              { filename: "/tmp/alice@example.test/private.mjs", lineno: 3 },
            ],
          },
        },
      ],
    },
    debug_meta: {
      images: [
        {
          type: "sourcemap",
          code_file: "/tmp/alice@example.test/private.mjs",
          debug_id: "64a8ba5a-6799-5465-8c8b-6b4417379ca2",
        },
      ],
    },
  });

  assert.equal(
    event.exception.values[0].stacktrace.frames[0].filename,
    "source",
  );
  assert.deepEqual(event.debug_meta.images, []);
});
