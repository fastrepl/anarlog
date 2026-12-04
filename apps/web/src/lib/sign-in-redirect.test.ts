import assert from "node:assert/strict";
import test from "node:test";

import { resolveAuthFlowContext } from "./auth-flow-context.ts";
import { sanitizeInternalReturnPath } from "./auth-redirect.ts";
import { signInRedirectSearch } from "./sign-in-redirect.ts";

test("the iOS app's marker survives the sign-in redirect", () => {
  assert.deepEqual(signInRedirectSearch("/app/account", { client: "ios" }), {
    flow: "web",
    redirect: "/app/account?client=ios",
    client: "ios",
  });
  assert.deepEqual(signInRedirectSearch("/app/account", {}), {
    flow: "web",
    redirect: "/app/account",
  });
});

test("a desktop integration link comes back from sign-in intact without starting desktop sign-in", () => {
  const desktopSearch = {
    flow: "desktop",
    scheme: "anarlog-dev",
    action: "connect",
    integration_id: "slack",
    callback_port: 49152,
    account_id: "180dc97e-633a-4766-9184-799f89db530b",
    state: "q0bWm3x6tq8rNw0ZcU9k2yY1pKcJr4h7tVb5sDz8f3E",
  };

  const search = signInRedirectSearch("/app/integration/", desktopSearch);

  assert.equal(resolveAuthFlowContext(search).flow, "web");
  const returned = new URL(
    sanitizeInternalReturnPath(search.redirect),
    "https://anarlog.so",
  );
  assert.equal(returned.pathname, "/app/integration/");
  assert.deepEqual(
    Object.fromEntries(returned.searchParams),
    Object.fromEntries(
      Object.entries(desktopSearch).map(([key, value]) => [key, String(value)]),
    ),
  );
});
