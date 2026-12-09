import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { QUIET_UPDATER } from "./desktop-release-train.mjs";
import {
  compare,
  sentryToken,
  usersByVersion,
} from "./desktop-release-watch.mjs";

const release = (sessions, crashFree, capture, summary) => ({
  sessions,
  crashFree,
  failures: { capture, summary },
});

test("a release with too few sessions on either side decides nothing", () => {
  assert.equal(
    compare(release(89, 0.9, 40, 40), release(444, 0.998, 16, 58)).verdict,
    "insufficient",
  );
  assert.equal(
    compare(release(459, 0.998, 16, 60), release(0, 1, 59, 27)).verdict,
    "insufficient",
  );
});

test("a release at the previous release's level is healthy", () => {
  const result = compare(
    release(300, 0.996, 14, 30),
    release(444, 0.998, 16, 58),
  );
  assert.deepEqual(result, { verdict: "healthy", reasons: [] });
});

test("more crashes or failures than the margins allow is a regression", () => {
  const baseline = release(444, 0.998, 16, 58);
  assert.deepEqual(compare(release(300, 0.99, 10, 30), baseline).reasons, [
    "crash-free sessions fell from 99.80% to 99.00%",
  ]);
  assert.deepEqual(compare(release(300, 0.998, 30, 30), baseline).reasons, [
    "capture failures rose from 3.60% to 10.00% of sessions",
  ]);
  assert.deepEqual(compare(release(300, 0.998, 10, 65), baseline).reasons, [
    "summary failures rose from 13.06% to 21.67% of sessions",
  ]);
  assert.equal(
    compare(release(300, 0.99, 30, 65), baseline).verdict,
    "regressed",
  );
});

test("the rollout counts each stable desktop release's users from Sentry's release list", () => {
  const release = (pkg, raw, users) => ({
    versionInfo: { package: pkg, version: { raw } },
    projects: [{ healthData: { totalUsers24h: users } }],
  });
  assert.deepEqual(
    usersByVersion([
      release("anarlog-desktop", "2.0.11", 146),
      release("anarlog-desktop", "2.0.12", 41),
      release("anarlog-desktop", "2.0.10", null),
      release("anarlog-desktop", "2.0.9", 2),
      release("anarlog-desktop", "1.4.34-dev.9979+9b42702", 3),
      release("anarlog-web", "0.0.384", 12),
    ]),
    [
      { version: "2.0.11", users: 146 },
      { version: "2.0.12", users: 41 },
      { version: "2.0.9", users: 2 },
    ],
  );
});

test("a Sentry token in the environment is used as is", async () => {
  assert.equal(await sentryToken({ SENTRY_AUTH_TOKEN: "token" }), "token");
});

const infisical = {
  INFISICAL_TOKEN: "identity",
  INFISICAL_PROJECT_ID: "project",
};

test("without one, the read token comes from Infisical prod:/anarlog/sentry", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", async () =>
    Response.json({ secret: { secretValue: "read-token" } }),
  );
  assert.equal(await sentryToken(infisical), "read-token");
  const [url, init] = fetch.mock.calls[0].arguments;
  const request = new URL(url);
  assert.equal(request.pathname, "/api/v4/secrets/SENTRY_READ_TOKEN");
  assert.equal(request.searchParams.get("projectId"), "project");
  assert.equal(request.searchParams.get("environment"), "prod");
  assert.equal(request.searchParams.get("secretPath"), "/anarlog/sentry");
  assert.equal(init.headers.Authorization, "Bearer identity");
});

test("a read token Infisical doesn't have fails after three tries", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const fetch = t.mock.method(
    globalThis,
    "fetch",
    async () => new Response(null, { status: 404 }),
  );
  const result = assert.rejects(
    sentryToken(infisical),
    /Missing SENTRY_READ_TOKEN in Infisical prod:\/anarlog\/sentry/,
  );
  for (let retry = 0; retry < 2; retry += 1) {
    await new Promise((resolve) => setImmediate(resolve));
    t.mock.timers.tick(10_000);
  }
  await result;
  assert.equal(fetch.mock.callCount(), 3);
});

test("the release watch skips until QUIET_UPDATER names a release", async () => {
  const watch = await readFile(
    ".github/workflows/desktop_release_watch.yaml",
    "utf8",
  );
  const [, program] = /quiet=\$\(node --input-type=module -e '([^']+)'\)/.exec(
    watch,
  );
  const result = spawnSync("node", ["--input-type=module", "-e", program], {
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout.trim(), QUIET_UPDATER ?? "");
  assert.match(
    watch,
    /if \[\[ -z "\$quiet" \]\]; then\n[^\n]*\n\s+echo "watch=false" >> "\$GITHUB_OUTPUT"\n\s+exit 0/,
  );
});
