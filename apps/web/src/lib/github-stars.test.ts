import assert from "node:assert/strict";
import test from "node:test";

import { createStarCache, fetchGitHubStars } from "./github-stars.ts";

test("keeps the last successful count across failures and retries", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1 });
  const results = [110, null, 109];
  const read = createStarCache(async () => results.shift() ?? null, 100);
  assert.deepEqual(await Promise.all([read(), read()]), [110, 110]);
  assert.equal(await read(), 110);
  t.mock.timers.tick(3_600_000);
  assert.equal(await read(), 110);
  assert.equal(await read(), 110);
  t.mock.timers.tick(60_000);
  assert.equal(await read(), 109);
});

test("cold starts use the build count or no count, never an invented number", async () => {
  for (const seed of [null, 0, 100]) {
    const read = createStarCache(async () => null, seed);
    assert.equal(await read(), seed);
  }
});

test("stars do not depend on the fork count", async (t) => {
  t.mock.method(globalThis, "fetch", async () =>
    Response.json({ stargazers_count: 123 }),
  );
  assert.equal(await fetchGitHubStars(), 123);
});

test("falls back to the public star counter when the API is unavailable", async (t) => {
  const responses = [
    new Response(null, { status: 403 }),
    new Response(
      '<span id="repo-stars-counter-star" title="10,123">10k</span>',
    ),
  ];
  t.mock.method(globalThis, "fetch", async () => responses.shift());
  assert.equal(await fetchGitHubStars(), 10123);
});

test("missing counters do not overwrite the last known value with zero", async (t) => {
  t.mock.method(globalThis, "fetch", async () => Response.json({}));
  assert.equal(await fetchGitHubStars(), null);
});
