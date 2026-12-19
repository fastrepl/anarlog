import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { after, test } from "node:test";

const db = new DatabaseSync(":memory:");
globalThis.noteAttachmentsDb = db;
const mocks = {
  "@/db": `export async function executeTransaction(statements) {
    const db = globalThis.noteAttachmentsDb; db.exec('BEGIN');
    try { const result = statements.map(({sql, params = []}) => db.prepare(sql).run(...params).changes); db.exec('COMMIT'); return result; }
    catch (error) { db.exec('ROLLBACK'); throw error; }
  }`,
  "expo-document-picker": `export async function getDocumentAsync() {
    return { canceled: false, assets: [{ uri: 'file:///picked/brief.pdf', name: 'brief.pdf', size: 42, mimeType: 'application/pdf' }] };
  }`,
  "expo-file-system": `export const Paths = { document: '/fixture' }; export const FileMode = { ReadOnly: 'r' };
  export class Directory { create() {} }
  export class File { get exists() { return false; } async copy() {} open() { return {}; } delete() {} }`,
  "@/data/file-sha256": `export async function hashFileSha256() { return { sha256: 'b'.repeat(64), sizeBytes: 42 }; }`,
  "@/attachment-sync/upload-runner": `export function requestMobileAttachmentUploads() {}`,
  "@/lib/ids": `export { randomUUID as id } from 'node:crypto'; export const nowIso = () => new Date().toISOString();`,
};
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    if (specifier === "@/data/note-attachment-model")
      return {
        url: new URL("./note-attachment-model.ts", import.meta.url).href,
        shortCircuit: true,
      };
    return next(specifier, context);
  },
});
const { pickAndCatalogNoteAttachment } = await import("./note-attachments.ts");
for (const name of [
  "20260710223922_canonical_data_model.sql",
  "20260717140000_attachment_local_state.sql",
  "20260717150000_attachment_transfer_jobs.sql",
  "20260717170000_attachment_cloud_sync_intent.sql",
]) {
  db.exec(
    readFileSync(
      new URL(`../../../../crates/db-app/migrations/${name}`, import.meta.url),
      "utf8",
    ),
  );
}
after(() => {
  hooks.deregister();
  db.close();
  delete globalThis.noteAttachmentsDb;
});

test("files attached to a device-home note are kept without backup or upload jobs", async () => {
  const keptHere = randomUUID();
  const synced = randomUUID();
  db.prepare(
    `INSERT INTO app_settings (id, value_json) VALUES ('device_home_workspace_id', '"device-home"')`,
  ).run();
  db.prepare(
    "INSERT INTO sessions (id, workspace_id) VALUES (?, 'device-home'), (?, 'personal')",
  ).run(keptHere, synced);

  for (const sessionId of [keptHere, synced]) {
    const result = await pickAndCatalogNoteAttachment(sessionId);
    assert.equal(result.status, "attached");
  }

  const backupOf = (sessionId) => ({
    ...db
      .prepare(
        `SELECT attachment.cloud_sync_enabled,
           (SELECT COUNT(*) FROM attachment_transfer_jobs AS job
            WHERE job.attachment_id = attachment.id AND job.direction = 'upload') AS uploads
         FROM session_attachments AS attachment WHERE attachment.session_id = ?`,
      )
      .get(sessionId),
  });
  assert.deepEqual(backupOf(keptHere), { cloud_sync_enabled: 0, uploads: 0 });
  assert.deepEqual(backupOf(synced), { cloud_sync_enabled: 1, uploads: 1 });
});
