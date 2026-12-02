import assert from "node:assert/strict";
import test from "node:test";

import {
  isConnectSessionFailed,
  resolveConnectSessionRequest,
  usesHeadlessOAuth,
} from "./integration-headless-auth.ts";

test("skips Connect UI for OAuth integrations that need no extra inputs", () => {
  assert.equal(usesHeadlessOAuth("outlook"), true);
  assert.equal(usesHeadlessOAuth("google-calendar"), true);
  assert.equal(usesHeadlessOAuth("slack"), true);
  assert.equal(usesHeadlessOAuth("notion"), true);
  assert.equal(usesHeadlessOAuth("unknown-api-key"), false);
});

test("keeps a cached connect session usable after a later refresh fails", () => {
  assert.equal(
    isConnectSessionFailed({
      isError: true,
      token: "cached-session",
    }),
    false,
  );
  assert.equal(
    isConnectSessionFailed({
      handedOffToken: "desktop-session",
      isError: true,
    }),
    false,
  );
  assert.equal(isConnectSessionFailed({ isError: true }), true);
  assert.equal(isConnectSessionFailed({ isError: false }), false);
});

test("switches web reconnect renewals to connect mode without connection_id after fallback", () => {
  assert.deepEqual(
    resolveConnectSessionRequest({
      action: "reconnect",
      connectionId: "stale-conn",
    }),
    { mode: "reconnect", connection_id: "stale-conn" },
  );
  assert.deepEqual(
    resolveConnectSessionRequest({
      action: "reconnect",
      connectionId: "stale-conn",
      previousSession: { mode: "connect" },
    }),
    { mode: "connect" },
  );
  assert.deepEqual(
    resolveConnectSessionRequest({
      action: "reconnect",
      connectionId: "live-conn",
      previousSession: { mode: "reconnect" },
    }),
    { mode: "reconnect", connection_id: "live-conn" },
  );
});
