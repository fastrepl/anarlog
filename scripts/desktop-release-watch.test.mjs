import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { QUIET_UPDATER } from "./desktop-release-train.mjs";
import {
  compare,
  desktopUsers,
  health,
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

// Answers the Sentry API like the fastrepl organization does, and records each request.
function mockSentry(t, { sessions, events, releases }) {
  const requests = [];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    const request = new URL(url);
    requests.push(request);
    assert.equal(init.headers.Authorization, "Bearer read-token");
    const path = `${request.origin}${request.pathname}`;
    if (path === "https://sentry.io/api/0/organizations/fastrepl/") {
      return Response.json({ links: { regionUrl: "https://us.sentry.io" } });
    }
    if (path === "https://us.sentry.io/api/0/projects/fastrepl/anarlog/") {
      return Response.json({ id: "42" });
    }
    const release = /release:"([^"]+)"/.exec(
      request.searchParams.get("query"),
    )?.[1];
    if (
      path === "https://us.sentry.io/api/0/organizations/fastrepl/sessions/"
    ) {
      return Response.json(sessions[release]);
    }
    if (path === "https://us.sentry.io/api/0/organizations/fastrepl/events/") {
      return Response.json(events[release]);
    }
    if (
      path === "https://us.sentry.io/api/0/organizations/fastrepl/releases/"
    ) {
      return Response.json(releases);
    }
    return new Response(null, { status: 404 });
  });
  return requests;
}

const totals = (sessions, crashFree) => ({
  groups: [
    {
      by: {},
      totals: {
        "sum(session)": sessions,
        "crash_free_rate(session)": crashFree,
      },
    },
  ],
});
const failures = (capture, summary) => ({
  data: [
    { "anarlog.operation": "session_start", "count()": capture },
    { "anarlog.operation": "note_enhancement", "count()": summary },
  ],
});

test("health reads each release's stable sessions and failures from Sentry", async (t) => {
  const requests = mockSentry(t, {
    sessions: {
      "anarlog-desktop@2.0.13": totals(300, 0.99),
      "anarlog-desktop@2.0.12": totals(444, 0.998),
    },
    events: {
      "anarlog-desktop@2.0.13": failures(30, 12),
      "anarlog-desktop@2.0.12": failures(16, 58),
    },
  });
  const metrics = await health({
    version: "2.0.13",
    previous: "2.0.12",
    published: "2026-12-10T00:00:00.000Z",
    now: "2026-12-10T12:00:00.000Z",
    token: "read-token",
  });
  assert.deepEqual(metrics, {
    current: {
      sessions: 300,
      crashFree: 0.99,
      failures: { capture: 30, summary: 12 },
    },
    previous: {
      sessions: 444,
      crashFree: 0.998,
      failures: { capture: 16, summary: 58 },
    },
  });
  const queries = requests.filter((request) =>
    /\/(sessions|events)\/$/.test(request.pathname),
  );
  assert.equal(queries.length, 4);
  for (const query of queries) {
    assert.equal(query.searchParams.get("project"), "42");
    assert.equal(query.searchParams.get("environment"), "stable");
  }
  const [current, , previous] = queries;
  assert.equal(current.searchParams.get("start"), "2026-12-10T00:00:00.000Z");
  assert.equal(current.searchParams.get("end"), "2026-12-10T12:00:00.000Z");
  assert.equal(previous.searchParams.get("start"), "2026-12-03T00:00:00.000Z");
  assert.equal(previous.searchParams.get("end"), "2026-12-10T00:00:00.000Z");
});

test("health fails when Sentry leaves out the crash-free rate or the failure rows", async (t) => {
  const watch = {
    version: "2.0.13",
    previous: "2.0.12",
    published: "2026-12-10T00:00:00.000Z",
    now: "2026-12-10T12:00:00.000Z",
    token: "read-token",
  };
  mockSentry(t, {
    sessions: { "anarlog-desktop@2.0.13": totals(300, null) },
    events: { "anarlog-desktop@2.0.13": failures(0, 0) },
  });
  await assert.rejects(health(watch), /incomplete health data/);
  t.mock.restoreAll();
  mockSentry(t, {
    sessions: { "anarlog-desktop@2.0.13": totals(300, 0.99) },
    events: { "anarlog-desktop@2.0.13": {} },
  });
  await assert.rejects(health(watch), /incomplete health data/);
});

test("the rollout reads desktop users from Sentry's stable release list", async (t) => {
  const requests = mockSentry(t, {
    releases: [
      {
        versionInfo: { package: "anarlog-desktop", version: { raw: "2.0.12" } },
        projects: [{ healthData: { totalUsers24h: 41 } }],
      },
    ],
  });
  assert.deepEqual(await desktopUsers("read-token"), [
    { version: "2.0.12", users: 41 },
  ]);
  const list = requests.at(-1).searchParams;
  assert.equal(list.get("project"), "42");
  assert.equal(list.get("environment"), "stable");
  assert.equal(list.get("query"), "anarlog-desktop@");
  assert.equal(list.get("healthStatsPeriod"), "24h");
});
