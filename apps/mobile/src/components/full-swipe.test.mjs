import assert from "node:assert/strict";
import test from "node:test";

import { fullSwipeAction } from "./full-swipe.ts";

test("a full swipe acts only on actual travel past 60% of the row", () => {
  assert.equal(fullSwipeAction(-80, 358), null);
  assert.equal(fullSwipeAction(80, 358), null);
  assert.equal(fullSwipeAction(-214, 358), null);
  assert.equal(fullSwipeAction(-215, 358), "delete");
  assert.equal(fullSwipeAction(215, 358), "moveToFolder");
  assert.equal(fullSwipeAction(-400, 0), null);
});
