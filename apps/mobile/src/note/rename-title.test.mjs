import assert from "node:assert/strict";
import test from "node:test";

import { renamedTitle } from "./rename-title.ts";

test("rename saves only a non-blank title that differs from the current one", () => {
  assert.equal(renamedTitle("  Weekly sync  ", "Standup"), "Weekly sync");
  assert.equal(renamedTitle("   ", "Standup"), null);
  assert.equal(renamedTitle(" Standup ", "Standup"), null);
  assert.equal(renamedTitle(" Standup ", " Standup "), null);
  assert.equal(renamedTitle("Kickoff", ""), "Kickoff");
});
