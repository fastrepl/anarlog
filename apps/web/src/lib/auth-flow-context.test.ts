import assert from "node:assert/strict";
import test from "node:test";

import {
  resolveAuthFlowContext,
  shouldReuseBrowserSession,
  toAuthFlowSearch,
} from "./auth-flow-context.ts";

test("explicit provider choices bypass the previous browser account", () => {
  for (const provider of ["apple", "google", "azure", "github"]) {
    assert.equal(shouldReuseBrowserSession({ provider }), false);
  }
});

test("email and SSO choices also bypass the previous browser account", () => {
  for (const view of ["email", "sso"]) {
    assert.equal(shouldReuseBrowserSession({ view }), false);
  }
});

test("switching accounts bypasses the previous browser account", () => {
  assert.equal(shouldReuseBrowserSession({ account: "switch" }), false);
});

test("generic sign-in links can still reuse an authenticated browser session", () => {
  assert.equal(shouldReuseBrowserSession({}), true);
});

test("restores desktop recovery context from the encoded Supabase redirect", () => {
  const context = resolveAuthFlowContext({
    redirectTo:
      "https://anarlog.so/callback/auth?flow=desktop&scheme=anarlog-staging&redirect=%2Fshare%2Finvite%2Fabc%2F&desktop_state=8d58e770-3a95-41ba-bfa1-ec03633a3a55",
  });

  assert.deepEqual(context, {
    flow: "desktop",
    scheme: "anarlog-staging",
    redirect: "/share/invite/abc/",
    desktop_state: "8d58e770-3a95-41ba-bfa1-ec03633a3a55",
  });
  assert.deepEqual(toAuthFlowSearch(context), context);
});

test("replaces a retired desktop scheme with the canonical Anarlog scheme", () => {
  assert.deepEqual(
    resolveAuthFlowContext({
      redirectTo:
        "https://anarlog.so/callback/auth?flow=desktop&scheme=hyprnote",
    }),
    { flow: "desktop", scheme: "anarlog" },
  );
});

test("defaults new desktop flows to the canonical Anarlog scheme", () => {
  assert.deepEqual(resolveAuthFlowContext({ flow: "desktop" }), {
    flow: "desktop",
    scheme: "anarlog",
  });
});

test("ignores unrelated redirect URLs and unsafe return paths", () => {
  assert.deepEqual(
    resolveAuthFlowContext({
      redirectTo: "https://attacker.example/callback?flow=desktop&scheme=char",
    }),
    { flow: "web" },
  );

  assert.deepEqual(
    resolveAuthFlowContext({
      flow: "web",
      redirect: "//attacker.example",
    }),
    { flow: "web", redirect: "/app/account/" },
  );
});

test("explicit route context takes precedence over template redirect context", () => {
  assert.deepEqual(
    resolveAuthFlowContext({
      flow: "web",
      redirect: "/app/account/",
      redirectTo:
        "https://anarlog.so/callback/auth?flow=desktop&scheme=anarlog-staging",
    }),
    { flow: "web", scheme: "anarlog-staging", redirect: "/app/account/" },
  );
});
