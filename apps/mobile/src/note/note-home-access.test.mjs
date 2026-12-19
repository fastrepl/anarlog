import assert from "node:assert/strict";
import test from "node:test";

import { defaultHomeChoices, visibleNoteHome } from "./note-home-access.ts";

const personal = { kind: "personal", workspaceId: "me" };
const device = { kind: "device", workspaceId: "phone" };

test("without Pro, only a note already on this phone shows its home so it can move back", () => {
  assert.equal(visibleNoteHome(personal, false), null);
  assert.equal(visibleNoteHome(device, false), device);
  assert.equal(visibleNoteHome(personal, true), personal);
});

test("without Pro, a phone default can only be reset to Personal", () => {
  const phoneDefault = [personal, { ...device, isDefault: true }];
  assert.deepEqual(defaultHomeChoices(phoneDefault, false), phoneDefault);
  assert.deepEqual(
    defaultHomeChoices([{ ...personal, isDefault: true }, device], false),
    [],
  );
  assert.deepEqual(
    defaultHomeChoices([{ ...personal, isDefault: true }, device], true),
    [{ ...personal, isDefault: true }, device],
  );
});
