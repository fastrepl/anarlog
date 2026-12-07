import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import test from "node:test";

const root = new URL("../", import.meta.url);
const mocks = {
  "react-native": `export const AppState = { addEventListener: () => ({ remove() {} }) };`,
  "@/attachment-sync/upload-runner": `export function requestMobileAttachmentUploads() {}`,
  "@/attachment-sync/upload-store": `export async function countDueMobileAttachmentUploads() { return 0; } export async function countFailedMobileAttachmentUploads() { return 0; }`,
  "@/lib/error-reporting": `export function captureOperationalError() {}`,
  "@/lib/ids": `export const nowIso = () => "2026-12-01T00:00:00.000Z";`,
  "@/sync/mobile-sync": `export function getMobileSyncSnapshot() { return { phase: "inactive", accountUserId: null, hasRecoveryKey: false, running: false, syncingNow: false, hasUnsentChanges: null, lastSyncAtMs: null, errorMessage: null, consecutiveFailures: 0 }; } export async function syncMobileNow() {}`,
  "../../modules/background-sync": `export default null;`,
};

const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (mocks[specifier]) {
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`,
        shortCircuit: true,
      };
    }
    if (specifier.startsWith("@/")) {
      const url = new URL(`${specifier.slice(2)}.ts`, root);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    if (specifier === "./mobile-sync") {
      return {
        url: `data:text/javascript,${encodeURIComponent(mocks["@/sync/mobile-sync"])}`,
        shortCircuit: true,
      };
    }
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      context.parentURL
    ) {
      const url = new URL(`${specifier}.ts`, context.parentURL);
      if (existsSync(url)) return { url: url.href, shortCircuit: true };
    }
    return next(specifier, context);
  },
});

const { createMobileBackgroundSyncCoordinator } =
  await import("./background-sync.ts");

test.after(() => {
  hooks.deregister();
});

const readySnapshot = {
  phase: "ready",
  accountUserId: "user-1",
  hasRecoveryKey: true,
  running: true,
  syncingNow: false,
  hasUnsentChanges: false,
  lastSyncAtMs: 1000,
  errorMessage: null,
  consecutiveFailures: 0,
};

async function flushMicrotasks() {
  for (let i = 0; i < 10; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

test("serializes native enable and disable transitions across rapid stop and reactivate", async () => {
  const events = [];
  let releaseDisable;
  const native = {
    async setEnabled(enabled) {
      events.push(`start:${enabled}`);
      if (!enabled) {
        await new Promise((resolve) => {
          releaseDisable = resolve;
        });
      }
      events.push(`end:${enabled}`);
    },
    async setPendingWork(remaining, synced) {
      events.push(`pending:${remaining}:${synced}`);
    },
    async finishBackgroundFlush() {},
    async notifySyncFailed() {},
  };

  const coordinator = createMobileBackgroundSyncCoordinator({
    native,
    appState: { addEventListener: () => ({ remove() {} }) },
    countDueUploads: async () => 1,
    countFailedUploads: async () => 0,
    getSyncSnapshot: () => readySnapshot,
    requestUploads: () => {},
    syncNow: async () => {},
    nowIso: () => "2026-12-01T00:00:00.000Z",
    reportError: () => {},
  });

  const first = coordinator.activate();
  await flushMicrotasks();
  assert.deepEqual(events, ["start:true", "end:true", "pending:1:false"]);

  first.stop();
  await flushMicrotasks();
  assert.equal(typeof releaseDisable, "function");

  // Reactivating while native.setEnabled(false) is still in flight must wait
  // for disable to finish before enabling the new epoch and re-reporting work.
  const second = coordinator.activate();
  await flushMicrotasks();
  assert.deepEqual(events, [
    "start:true",
    "end:true",
    "pending:1:false",
    "start:false",
  ]);

  releaseDisable();
  await flushMicrotasks();
  assert.deepEqual(events, [
    "start:true",
    "end:true",
    "pending:1:false",
    "start:false",
    "end:false",
    "start:true",
    "end:true",
    "pending:1:false",
  ]);

  // Stopping an already-superseded handle is a no-op.
  first.stop();
  await flushMicrotasks();
  assert.equal(events.at(-1), "pending:1:false");

  second.stop();
});

test("resets lastReported per epoch, drops stale epoch updates, and retries after a bridge error", async () => {
  const pendingCalls = [];
  let failPendingOnce = false;
  let countCall = 0;
  let resolveStaleCount;

  const native = {
    async setEnabled() {},
    async setPendingWork(remaining, synced) {
      if (failPendingOnce) {
        failPendingOnce = false;
        throw new Error("bridge busy");
      }
      pendingCalls.push({ remaining, synced });
    },
    async finishBackgroundFlush() {},
    async notifySyncFailed() {},
  };

  const coordinator = createMobileBackgroundSyncCoordinator({
    native,
    appState: { addEventListener: () => ({ remove() {} }) },
    countDueUploads: async () => {
      countCall += 1;
      if (countCall === 2) {
        return await new Promise((resolve) => {
          resolveStaleCount = resolve;
        });
      }
      return 2;
    },
    countFailedUploads: async () => 0,
    getSyncSnapshot: () => readySnapshot,
    requestUploads: () => {},
    syncNow: async () => {},
    nowIso: () => "2026-12-01T00:00:00.000Z",
    reportError: () => {},
  });

  const first = coordinator.activate();
  await flushMicrotasks();
  assert.deepEqual(pendingCalls, [{ remaining: 2, synced: false }]);

  // Start an update in epoch 1 that resolves only after epoch 2 is active.
  first.refresh();
  await flushMicrotasks();
  assert.equal(typeof resolveStaleCount, "function");

  first.stop();
  failPendingOnce = true;
  const second = coordinator.activate();
  await flushMicrotasks();
  // First attempt in epoch 2 failed; lastReported must remain unset so retry succeeds.
  assert.deepEqual(pendingCalls, [{ remaining: 2, synced: false }]);

  resolveStaleCount(99);
  await flushMicrotasks();
  // Stale epoch 1 count (99) must be ignored.
  assert.deepEqual(pendingCalls, [{ remaining: 2, synced: false }]);

  second.refresh();
  await flushMicrotasks();
  assert.deepEqual(pendingCalls, [
    { remaining: 2, synced: false },
    { remaining: 2, synced: false },
  ]);

  second.stop();
});
