import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { afterEach, beforeEach, test } from "node:test";

import {
  mapSearchSuggestionRows,
  MAX_RECENT_SESSIONS,
  MAX_SUGGESTED_NOTES,
  recentSessionsKey,
  REMEMBER_RECENT_SESSION_SQL,
  SEARCH_SUGGESTIONS_SQL,
} from "./recent-sessions-query.ts";

const alice = "11111111-1111-1111-1111-111111111111";
const bob = "22222222-2222-2222-2222-222222222222";
let db;
beforeEach(() => {
  db = new DatabaseSync(":memory:");
  for (const name of [
    "20260710223922_canonical_data_model.sql",
    "20260717120000_e2ee_replica.sql",
    "20260723120000_e2ee_dirty_rows.sql",
    "20260909140000_e2ee_edit_conflicts.sql",
    "20260916043000_local_library_connections.sql",
  ])
    db.exec(
      readFileSync(
        new URL(
          `../../../../crates/db-app/migrations/${name}`,
          import.meta.url,
        ),
        "utf8",
      ),
    );
});
afterEach(() => db.close());

let created = 0;
function insert(id, owner = alice) {
  created += 1;
  db.prepare(
    "INSERT INTO sessions (id, title, created_at, owner_user_id) VALUES (?, ?, ?, ?)",
  ).run(
    id,
    id,
    new Date(Date.UTC(2026, 0, 1, 0, created)).toISOString(),
    owner,
  );
}
const open = (id, account = alice) =>
  db
    .prepare(REMEMBER_RECENT_SESSION_SQL)
    .run(recentSessionsKey(account), id, "2026-12-22T00:00:00.000Z");
const suggestions = (account = alice) =>
  mapSearchSuggestionRows(
    db.prepare(SEARCH_SUGGESTIONS_SQL).all(account, recentSessionsKey(account)),
  );
const titles = (sessions) => sessions.map((session) => session.title);
const recent = (account = alice) => titles(suggestions(account).recent);
const stored = (account = alice) =>
  JSON.parse(
    db
      .prepare("SELECT value_json FROM app_settings WHERE id = ?")
      .get(recentSessionsKey(account)).value_json,
  );

test("recent notes stay most recently opened first, deduped and capped", () => {
  const ids = Array.from({ length: 12 }, (_, index) => `n${index}`);
  for (const id of ids) insert(id);
  assert.deepEqual(recent(), []);
  for (const id of [...ids, "n9"]) open(id);
  assert.equal(stored().length, MAX_RECENT_SESSIONS);
  assert.deepEqual(recent(), ["n9", "n11", "n10", "n8", "n7"]);
});

test("recent notes show current titles and skip deleted or missing notes", () => {
  for (const id of ["a", "b", "c", "d", "e", "f"]) {
    insert(id);
    open(id);
  }
  open("missing");
  db.prepare("UPDATE sessions SET title = 'renamed' WHERE id = 'e'").run();
  db.prepare("UPDATE sessions SET deleted_at = 'x' WHERE id = 'f'").run();
  assert.deepEqual(stored()[0], "f");
  assert.deepEqual(recent(), ["renamed", "d", "c", "b", "a"]);
});

test("recent notes stay within the account that can see them", () => {
  insert("mine");
  insert("theirs", bob);
  open("mine", alice);
  open("theirs", alice);
  open("theirs", bob);
  assert.deepEqual(recent(alice), ["mine"]);
  assert.deepEqual(titles(suggestions(alice).notes), []);
  assert.deepEqual(recent(bob), ["theirs"]);
  assert.deepEqual(titles(suggestions(bob).notes), []);
});

test("all notes follow recent notes newest first without repeating them", () => {
  const ids = Array.from(
    { length: MAX_SUGGESTED_NOTES + 3 },
    (_, index) => `n${index}`,
  );
  for (const id of ids) insert(id);
  const fresh = suggestions();
  assert.deepEqual(fresh.recent, []);
  assert.equal(fresh.notes[0].title, ids.at(-1));
  assert.equal(fresh.notes.length, MAX_SUGGESTED_NOTES);
  assert.equal(fresh.hasMore, true);
  for (const id of ["n0", "n1", "n2", "n3", "n4", "n5"]) open(id);
  const { recent: shown, notes } = suggestions();
  assert.deepEqual(titles(shown), ["n5", "n4", "n3", "n2", "n1"]);
  assert.equal(notes.length, ids.length - shown.length);
  assert.equal(
    notes.some((note) => ["n1", "n2", "n3", "n4", "n5"].includes(note.title)),
    false,
  );
  assert.deepEqual(titles(notes.slice(-2)), ["n6", "n0"]);
});

test("a malformed recent list is replaced instead of breaking search", () => {
  insert("a");
  db.prepare(
    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?, 'nope', 'x')",
  ).run(recentSessionsKey(alice));
  assert.deepEqual(recent(), []);
  open("a");
  assert.deepEqual(recent(), ["a"]);
});
