import assert from "node:assert/strict";
import test from "node:test";

import { defaultHomeChoices, visibleNoteHome } from "./note-home-access.ts";

const personal = { kind: "personal", workspaceId: "me" };
const device = { kind: "device", workspaceId: "phone" };
const pro = { signedIn: true, pro: true };
const lapsed = { signedIn: true, pro: false };

test("without Pro, only a note already on this phone shows its home so it can move back", () => {
  assert.equal(visibleNoteHome(personal, lapsed), null);
  assert.equal(visibleNoteHome(device, lapsed), device);
  assert.equal(visibleNoteHome(personal, pro), personal);
});

test("without Pro, a phone default can only be reset to Personal", () => {
  const phoneDefault = [personal, { ...device, isDefault: true }];
  assert.deepEqual(defaultHomeChoices(phoneDefault, lapsed), phoneDefault);
  assert.deepEqual(
    defaultHomeChoices([{ ...personal, isDefault: true }, device], lapsed),
    [],
  );
  assert.deepEqual(
    defaultHomeChoices([{ ...personal, isDefault: true }, device], pro),
    [{ ...personal, isDefault: true }, device],
  );
});

test("signed out, cached homes show no home controls", () => {
  const signedOut = { signedIn: false, pro: false };
  assert.equal(visibleNoteHome(device, signedOut), null);
  assert.deepEqual(
    defaultHomeChoices([personal, { ...device, isDefault: true }], signedOut),
    [],
  );
});
