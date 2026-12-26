import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { after, test } from "node:test";

const db = new DatabaseSync(":memory:");
globalThis.noteSyncTest = { db };
const root = new URL("../", import.meta.url);
const stubs = {
  "@/db": `const {db} = globalThis.noteSyncTest;
    export async function execute(sql, params = []) { return db.prepare(sql).all(...params); }
    export async function executeTransaction(statements) {
      db.exec('BEGIN');
      try {
        const result = statements.map(({sql, params}) => db.prepare(sql).run(...params).changes);
        db.exec('COMMIT'); return result;
      } catch (error) { db.exec('ROLLBACK'); throw error; }
    }
    export function useLiveQuery({sql, params, mapRows}) {
      return {data: mapRows(db.prepare(sql).all(...params)), isLoading: false};
    }`,
  "@/lib/analytics": "export function captureAnalytics() {}",
  "@/lib/ids":
    "export {randomUUID as id} from 'node:crypto'; export const nowIso = () => new Date().toISOString(); export const DEFAULT_USER_ID = 'user';",
};
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (stubs[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/"))
      return {
        url: new URL(`${specifier.slice(2)}.ts`, root).href,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});
const { createSession, saveSessionNote, useSessionDetail } =
  await import("./session.ts");
const { useSessionSearch } = await import("./search.ts");
const { useSessionVersionHistory, restoreHistoryEntry } =
  await import("./conflicts.ts");
const { createNoteDraft } = await import("../note/note-draft.ts");
for (const name of [
  "20260414120000_calendars_events.sql",
  "20260710223922_canonical_data_model.sql",
  "20260717120000_e2ee_replica.sql",
  "20260723120000_e2ee_dirty_rows.sql",
  "20260909140000_e2ee_edit_conflicts.sql",
  "20260909150000_session_document_versions.sql",
  "20260916043000_local_library_connections.sql",
  "20261208090000_note_home_rules.sql",
])
  db.exec(
    readFileSync(
      new URL(`../../../../crates/db-app/migrations/${name}`, import.meta.url),
      "utf8",
    ),
  );
after(() => {
  hooks.deregister();
  db.close();
  delete globalThis.noteSyncTest;
});

test("opening before note sync never saves empty content, and racing edits preserve both versions", async () => {
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('meeting', 'Weekly planning')",
  );
  let current = useSessionDetail("meeting").data;
  let conflicts = 0;
  let releaseSave;
  let delaySave = false;
  const draft = createNoteDraft({
    getNote: () => current,
    saveNote: async (input) => {
      if (delaySave)
        await new Promise((resolve) => {
          releaseSave = resolve;
        });
      return saveSessionNote("meeting", input);
    },
    saveTitle: async () => {},
    onError: (error) => {
      throw error;
    },
    onConflict: () => {
      conflicts++;
    },
  });
  assert.equal(current.document, null);
  assert.equal(current.plainEditable, false);
  draft.edit({ body: "" });
  await draft.flush(true);
  assert.equal(
    db.prepare("SELECT count(*) AS count FROM session_documents").get().count,
    0,
  );

  db.prepare(
    "INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('meeting', 'meeting', 'note', 'markdown', ?)",
  ).run("# Weekly planning\n\nDesktop notes");
  current = useSessionDetail("meeting").data;
  assert.equal(current.noteText, "Desktop notes");
  assert.equal(current.plainEditable, true);
  await draft.flush(true);
  assert.equal(
    db.prepare("SELECT body FROM session_documents").get().body,
    current.document.body,
  );

  delaySave = true;
  draft.edit({ body: "First edit", bodyFormat: "markdown" });
  const saving = draft.flush(true);
  draft.edit({ body: "Latest edit", bodyFormat: "markdown" });
  releaseSave();
  await saving;
  delaySave = false;
  await draft.flush(true);
  assert.equal(
    db.prepare("SELECT body FROM session_documents").get().body,
    "# Weekly planning\n\nLatest edit",
  );
  draft.observeBody();
  assert.equal(draft.body().text, "Latest edit");
  current = useSessionDetail("meeting").data;
  draft.observeBody();
  assert.equal(draft.body(), null);
  assert.equal(conflicts, 0);

  draft.edit({ body: "Mobile draft", bodyFormat: "markdown" });
  db.prepare("UPDATE session_documents SET body = ? WHERE id = 'meeting'").run(
    "# Weekly planning\n\nNew desktop content",
  );
  current = useSessionDetail("meeting").data;
  await draft.flush(true);
  assert.equal(conflicts, 1);
  assert.equal(
    db.prepare("SELECT body FROM session_documents").get().body,
    "# Weekly planning\n\nNew desktop content",
  );
  const recovered = useSessionVersionHistory("meeting").data.find(
    (entry) => entry.body === "# Weekly planning\n\nMobile draft",
  );
  assert.ok(recovered?.conflictId);
  assert.equal(recovered.bodyFormat, "markdown");
  assert.equal(draft.body(), null);
  assert.deepEqual(draft.snapshot(), {});

  draft.edit({ body: "Edit before deletion", bodyFormat: "markdown" });
  db.exec("UPDATE sessions SET deleted_at = 'deleted' WHERE id = 'meeting'");
  await draft.flush(true);
  assert.equal(
    db.prepare("SELECT deleted_at FROM sessions").get().deleted_at,
    "deleted",
  );
  assert.equal(
    db.prepare("SELECT body FROM session_documents").get().body,
    "# Weekly planning\n\nNew desktop content",
  );
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('offline', ''); INSERT INTO session_documents (id, session_id, kind) VALUES ('offline', 'offline', 'note')",
  );
  const offline = useSessionDetail("offline").data;
  assert.equal(offline.plainEditable, true);
  assert.equal(
    typeof (await saveSessionNote("offline", {
      base: offline.document,
      title: "",
      bodyText: "Written offline",
      bodyFormat: "prosemirror_json",
    })),
    "string",
  );
  assert.equal(useSessionDetail("offline").data.noteText, "Written offline");
});

test("a remote rename preserves the body edit as a conflict instead of writing an old heading", async () => {
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('renamed', 'Planning'); INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('renamed', 'renamed', 'note', 'markdown', '# Planning\n\nOriginal')",
  );
  const base = useSessionDetail("renamed").data.document;
  db.exec("UPDATE sessions SET title = 'Roadmap' WHERE id = 'renamed'");
  assert.equal(
    await saveSessionNote("renamed", {
      title: "Planning",
      baseTitle: "Planning",
      base,
      bodyText: "Mobile edit",
      bodyFormat: "markdown",
    }),
    null,
  );
  assert.equal(useSessionDetail("renamed").data.title, "Roadmap");
  assert.equal(useSessionDetail("renamed").data.noteText, "Original");
  assert.ok(
    useSessionVersionHistory("renamed").data.some((entry) =>
      entry.body.includes("Mobile edit"),
    ),
  );
});

test("fallback note conflicts retain their identity through history and restore", async () => {
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('fallback-session', 'Planning'); INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('fallback-note', 'fallback-session', 'note', 'markdown', '# Planning\n\nOriginal')",
  );
  const base = useSessionDetail("fallback-session").data.document;
  db.exec(
    "UPDATE session_documents SET body = '# Planning\n\nRemote' WHERE id = 'fallback-note'",
  );
  assert.equal(
    await saveSessionNote("fallback-session", {
      title: "Planning",
      baseTitle: "Planning",
      base,
      bodyText: "Lost draft",
      bodyFormat: "markdown",
    }),
    null,
  );
  const entry = useSessionVersionHistory("fallback-session").data.find(
    (entry) => entry.body.includes("Lost draft"),
  );
  assert.equal(entry.documentId, "fallback-note");
  await restoreHistoryEntry("fallback-session", entry);
  assert.equal(
    useSessionDetail("fallback-session").data.noteText,
    "Lost draft",
  );
  assert.equal(
    db
      .prepare(
        "SELECT count(*) AS n FROM session_documents WHERE session_id = 'fallback-session'",
      )
      .get().n,
    1,
  );
});

test("deleted note history restores into the currently visible document", async () => {
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('deleted-source', 'Planning'); INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('old-source', 'deleted-source', 'note', 'markdown', '# Planning\n\nOriginal')",
  );
  db.exec(
    "UPDATE session_documents SET body = '# Planning\n\nChanged' WHERE id = 'old-source'; UPDATE session_documents SET deleted_at = '2026-10-26' WHERE id = 'old-source'; INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('deleted-source', 'deleted-source', 'note', 'markdown', '# Planning\n\nCurrent')",
  );
  const entry = useSessionVersionHistory("deleted-source").data.find((entry) =>
    entry.body.includes("Original"),
  );
  assert.ok(entry);
  await restoreHistoryEntry("deleted-source", entry);
  assert.equal(useSessionDetail("deleted-source").data.noteText, "Original");
  assert.equal(
    db
      .prepare(
        "SELECT deleted_at FROM session_documents WHERE id = 'old-source'",
      )
      .get().deleted_at,
    "2026-10-26",
  );
});

test("restoring a deleted meeting rejects without resolving its conflict", async () => {
  db.exec(
    "INSERT INTO sessions (id, title) VALUES ('deleted-meeting', 'Planning'); INSERT INTO session_documents (id, session_id, kind, body_format, body) VALUES ('deleted-meeting', 'deleted-meeting', 'note', 'markdown', '# Planning\n\nOriginal')",
  );
  const base = useSessionDetail("deleted-meeting").data.document;
  db.exec(
    "UPDATE session_documents SET body = '# Planning\n\nRemote' WHERE id = 'deleted-meeting'",
  );
  await saveSessionNote("deleted-meeting", {
    title: "Planning",
    baseTitle: "Planning",
    base,
    bodyText: "Lost draft",
    bodyFormat: "markdown",
  });
  const entry = useSessionVersionHistory("deleted-meeting").data.find(
    (entry) => entry.conflictId,
  );
  assert.ok(entry);
  db.exec(
    "UPDATE sessions SET deleted_at = '2026-10-26' WHERE id = 'deleted-meeting'; UPDATE session_documents SET deleted_at = '2026-10-26' WHERE id = 'deleted-meeting'",
  );
  await assert.rejects(
    restoreHistoryEntry("deleted-meeting", entry),
    /no longer available/,
  );
  assert.equal(
    db
      .prepare("SELECT resolved_at FROM e2ee_field_conflicts WHERE id = ?")
      .get(entry.conflictId).resolved_at,
    null,
  );
  assert.equal(
    db
      .prepare(
        "SELECT body FROM session_documents WHERE id = 'deleted-meeting'",
      )
      .get().body,
    "# Planning\n\nRemote",
  );
});

test("note search matches visible ProseMirror content and skips metadata", async () => {
  for (const [title, bodyText] of [
    [
      "quick chat with Mike",
      "talked to Mike this morning, apparently the login issue is still happening on some android phones. he said he'll take another look tomorrow",
    ],
    [
      "stuff to fix",
      "David asked me to double check which file type we're gonna support for audio exports. totally forgot to bring this up yesterday, will ask him after lunch",
    ],
  ]) {
    db.prepare("INSERT INTO sessions (id, title) VALUES (?, ?)").run(
      title,
      title,
    );
    await saveSessionNote(title, {
      title,
      bodyText,
      bodyFormat: "prosemirror_json",
    });
  }
  db.prepare(
    `UPDATE session_documents
     SET body = json_insert(body, '$.content[#]', json(?), '$.content[#]', json(?))
     WHERE session_id = ? AND kind = 'note'`,
  ).run(
    JSON.stringify({
      type: "paragraph",
      content: [
        {
          type: "mention-@",
          attrs: { label: "Juniper", id: "hidden-id-person" },
        },
        { type: "text", text: "지난주 회의록" },
        {
          type: "appLink",
          attrs: {
            provider: "github",
            kind: "issue",
            url: "https://github.com/acme/frontend/issues/42",
            owner: "acme",
            repo: "frontend",
            number: 42,
          },
        },
        {
          type: "appLink",
          attrs: {
            provider: "notion",
            kind: "page",
            url: "https://www.notion.so/acme/roadmap",
            resourceTitle: "분기 로드맵",
          },
        },
      ],
    }),
    JSON.stringify({
      type: "fileAttachment",
      attrs: { name: "agenda.pdf", attachmentId: "hidden-id-file" },
    }),
    "quick chat with Mike",
  );

  const { results } = useSessionSearch("type", null);
  assert.deepEqual(
    results.map((row) => row.title),
    ["stuff to fix"],
  );
  for (const term of ["content", "hidden-id", "provider"]) {
    assert.deepEqual(useSessionSearch(term, null).results, []);
  }
  for (const term of [
    "Juniper",
    "agenda.pdf",
    "acme/frontend",
    "분기 로드맵",
    "회의록",
  ]) {
    assert.deepEqual(
      useSessionSearch(term, null).results.map((row) => row.title),
      ["quick chat with Mike"],
    );
  }
});

test("new notes join the default note home", async () => {
  db.exec(`INSERT INTO app_settings (id, value_json) VALUES
    ('cloudsync_workspace_binding', '{"workspace_id":"personal","account_user_id":null}'),
    ('device_home_workspace_id', '"device"'),
    ('note_home_default', '"device"')`);
  const device = await createSession({ trackCreated: false });
  db.exec(
    `UPDATE app_settings SET value_json = '"gone"' WHERE id = 'note_home_default'`,
  );
  const fallback = await createSession({ trackCreated: false });
  db.exec(`DELETE FROM app_settings WHERE id = 'note_home_default'`);
  const personal = await createSession({ trackCreated: false });
  const homes = (sessionId) =>
    db
      .prepare(
        `SELECT workspace_id FROM sessions WHERE id = ?1
         UNION ALL SELECT workspace_id FROM session_documents WHERE session_id = ?1`,
      )
      .all(sessionId)
      .map((row) => row.workspace_id);
  assert.deepEqual(homes(personal), ["personal", "personal"]);
  assert.deepEqual(homes(device), ["device", "device"]);
  assert.deepEqual(homes(fallback), ["personal", "personal"]);
  assert.deepEqual(
    db
      .prepare("SELECT workspace_id FROM humans")
      .all()
      .map((row) => row.workspace_id),
    ["personal"],
  );
});
