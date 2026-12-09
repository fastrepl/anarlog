import assert from "node:assert/strict";
import test from "node:test";

import { compare } from "./desktop-release-watch.mjs";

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
