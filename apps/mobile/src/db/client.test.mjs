import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";

const sourceRoot = new URL("../", import.meta.url);
const fixture = (globalThis.dbClientFixture = {
  reports: [],
  bridge: {
    configureAttachmentStorage() {},
    cloudsyncStatus: () => {
      throw new Error("status read failed");
    },
  },
});

const modules = {
  "expo-file-system": `export class Directory { create() {} }
    export class File { uri = 'file:///documents/SQLite/anarlog.db'; }
    export const Paths = { document: { uri: 'file:///documents' }, cache: { uri: 'file:///cache' } };`,
  "@anlg/mobile-bridge": `export const MobileDbBridge = { open: () => globalThis.dbClientFixture.bridge };`,
  "@/db/reset": `export function applyPendingLocalDatabaseReset() { return null; }`,
  "@/lib/error-reporting": `export function captureOperationalError(_error, { operation }) { globalThis.dbClientFixture.reports.push(operation); }`,
};

registerHooks({
  resolve(specifier, context, next) {
    if (modules[specifier])
      return {
        url: `data:text/javascript,${encodeURIComponent(modules[specifier])}`,
        shortCircuit: true,
      };
    if (specifier.startsWith("@/"))
      return {
        url: new URL(`${specifier.slice(2)}.ts`, sourceRoot).href,
        shortCircuit: true,
      };
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(sourceRoot.href)
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(fileURLToPath(url)))
        return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const { getSyncStatus } = await import("./client.ts");

beforeEach(() => {
  fixture.reports = [];
});

test("a failed status read leaves reporting to the sync poller, which reports once per streak", async () => {
  await assert.rejects(getSyncStatus(), /status read failed/);
  assert.deepEqual(fixture.reports, []);
});
