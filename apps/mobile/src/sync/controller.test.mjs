import assert from "node:assert/strict";
import test from "node:test";

import { MobileSyncController } from "./controller.ts";

const session = {
  apiUrl: "https://api.anarlog.test",
  accessToken: "access-token",
  accountUserId: "user-123",
};

const status = {
  configured: true,
  running: true,
  has_unsent_changes: false,
  last_sync_at_ms: 1234,
  last_error: null,
  consecutive_failures: 0,
};

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 50; attempt += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.fail("condition was not reached");
}

const instantSettle = { intervalMs: 0, timeoutMs: 0 };

function dependencies(overrides = {}) {
  return {
    readRecoveryKey: async () => "recovery-key",
    saveRecoveryKey: async () => {},
    deleteRecoveryKey: async () => {},
    generateRecoveryKey: async () => "generated-recovery-key",
    inspectRecoveryKey: async () => ({
      keyId: "ABCDEFGHIJKLMNOPQRSTUV",
      memberPublicKey: "A".repeat(43),
    }),
    claimIdentity: async () => {},
    getDevice: async () => ({ fingerprint: "device-1234" }),
    enrollDevice: async () => ({ status: "first_device" }),
    bootstrap: async () => "configured",
    stop: async () => {},
    syncNow: async () => {},
    getStatus: async () => status,
    reportError: () => {},
    ...overrides,
  };
}

test("silently establishes encryption for the first device", async () => {
  let saved;
  let claimCount = 0;
  let bootstrapKey;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => null,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      claimIdentity: async () => {
        claimCount += 1;
      },
      bootstrap: async (_session, recoveryKey) => {
        bootstrapKey = recoveryKey;
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);

  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(saved, "generated-recovery-key");
  assert.equal(bootstrapKey, "generated-recovery-key");
  assert.equal(claimCount, 1);
});

test("boots the native replica with the stored account key", async () => {
  let bootstrapArguments;
  const controller = new MobileSyncController(
    dependencies({
      bootstrap: async (...args) => {
        bootstrapArguments = args;
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);

  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.deepEqual(bootstrapArguments, [
    session,
    "recovery-key",
    { fingerprint: "device-1234" },
  ]);
  assert.deepEqual(controller.getSnapshot(), {
    phase: "ready",
    accountUserId: "user-123",
    hasRecoveryKey: true,
    running: true,
    syncingNow: false,
    hasUnsentChanges: false,
    lastSyncAtMs: 1234,
    errorMessage: null,
    consecutiveFailures: 0,
    verification: null,
  });
});

test("ignores a stale activation before booting the next account", async () => {
  let resolveFirstRead;
  const readRecoveryKey = (accountUserId) => {
    if (accountUserId === "user-123") {
      return new Promise((resolve) => {
        resolveFirstRead = resolve;
      });
    }
    return Promise.resolve("second-key");
  };
  const bootstrappedAccounts = [];
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey,
      bootstrap: async (activeSession) => {
        bootstrappedAccounts.push(activeSession.accountUserId);
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => resolveFirstRead !== undefined);
  controller.activate({ ...session, accountUserId: "user-456" });
  resolveFirstRead("first-key");

  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.deepEqual(bootstrappedAccounts, ["user-456"]);
});

test("keeps working locally while another device approves enrollment", async () => {
  let saved = null;
  let claimCount = 0;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => null,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      enrollDevice: async () => ({ status: "pending", verification: null }),
      claimIdentity: async () => {
        claimCount += 1;
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  controller.activate(session);

  await waitFor(() => controller.getSnapshot().phase === "approval_pending");
  assert.equal(saved, null);
  assert.equal(claimCount, 0);
  assert.equal(controller.getSnapshot().running, false);
});

test("rolls back secure storage when the server rejects a new identity", async () => {
  let saved = null;
  let deleted = false;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      deleteRecoveryKey: async () => {
        deleted = true;
        saved = null;
      },
      claimIdentity: async () => {
        throw Object.assign(new Error("identity mismatch"), {
          code: "identity_mismatch",
        });
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "approval_pending");
  assert.equal(deleted, true);
  assert.equal(saved, null);
});

test("uses the refreshed session when managed enrollment finishes", async () => {
  let saved = null;
  let claimedAccessToken;
  let bootstrappedAccessToken;
  let firstEnrollmentResolve;
  let enrollmentCalls = 0;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      claimIdentity: async (activeSession) => {
        claimedAccessToken = activeSession.accessToken;
      },
      enrollDevice: async () => {
        enrollmentCalls += 1;
        if (enrollmentCalls === 1) {
          return await new Promise((resolve) => {
            firstEnrollmentResolve = resolve;
          });
        }
        return {
          status: "recovered",
          recoveryKey: "approved-recovery-key",
          completeEnrollment: async () => {},
        };
      },
      bootstrap: async (activeSession) => {
        bootstrappedAccessToken = activeSession.accessToken;
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => firstEnrollmentResolve !== undefined);

  controller.activate({ ...session, accessToken: "refreshed-token" });
  firstEnrollmentResolve({ status: "pending" });
  await waitFor(() => controller.getSnapshot().phase === "ready");

  assert.equal(saved, "approved-recovery-key");
  assert.equal(claimedAccessToken, "refreshed-token");
  assert.equal(bootstrappedAccessToken, "refreshed-token");
});

test("keeps a recovered enrollment reusable until identity claim succeeds", async () => {
  let saved = null;
  let enrollmentCompleted = false;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      deleteRecoveryKey: async () => {
        saved = null;
      },
      enrollDevice: async () => ({
        status: "recovered",
        recoveryKey: "approved-recovery-key",
        completeEnrollment: async () => {
          enrollmentCompleted = true;
        },
      }),
      claimIdentity: async () => {
        throw Object.assign(new Error("identity mismatch"), {
          code: "identity_mismatch",
        });
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);

  await waitFor(() => controller.getSnapshot().phase === "identity_mismatch");
  assert.equal(saved, null);
  assert.equal(enrollmentCompleted, false);
});

test("cancelling after the codes match never installs the sealed key", async () => {
  let saved = null;
  let claimCount = 0;
  let consumed = false;
  let enrollCalls = 0;
  let resolveSealed;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      claimIdentity: async () => {
        claimCount += 1;
      },
      enrollDevice: async (_session, _device, attempt) => {
        enrollCalls += 1;
        if (enrollCalls === 1) {
          attempt.approval = {
            requestId: "request-1",
            approverPublicKey: "P".repeat(43),
            code: "123456",
            confirmed: false,
          };
          return {
            status: "pending",
            verification: { code: "123456", confirmed: false },
          };
        }
        return await new Promise((resolve) => {
          resolveSealed = resolve;
        });
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "approval_pending");

  controller.confirmEnrollmentCode("123456");
  await waitFor(() => resolveSealed !== undefined);
  controller.cancelEnrollment();
  resolveSealed({
    status: "recovered",
    recoveryKey: "approved-recovery-key",
    completeEnrollment: async () => {
      consumed = true;
    },
  });
  for (let tick = 0; tick < 5; tick += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }

  assert.equal(controller.getSnapshot().phase, "approval_cancelled");
  assert.equal(saved, null);
  assert.equal(claimCount, 0);
  assert.equal(consumed, false);
});

test("reports finishing while committing the approved key and never offers cancel after it", async () => {
  let enrollCalls = 0;
  let rejectClaim;
  let storedKey = null;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => storedKey,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        storedKey = recoveryKey;
      },
      deleteRecoveryKey: async () => {
        storedKey = null;
      },
      enrollDevice: async (_session, _device, attempt) => {
        enrollCalls += 1;
        if (enrollCalls > 1) {
          return {
            status: "recovered",
            recoveryKey: "approved-recovery-key",
            completeEnrollment: async () => {},
          };
        }
        attempt.approval = {
          requestId: "request-1",
          approverPublicKey: "P".repeat(43),
          code: "123456",
          confirmed: false,
        };
        return {
          status: "pending",
          verification: { code: "123456", confirmed: false },
        };
      },
      claimIdentity: () =>
        new Promise((_resolve, reject) => {
          rejectClaim = reject;
        }),
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "approval_pending");

  controller.confirmEnrollmentCode("123456");
  await waitFor(() => rejectClaim !== undefined);
  controller.cancelEnrollment();
  assert.equal(controller.getSnapshot().phase, "approval_pending");
  assert.deepEqual(controller.getSnapshot().verification, {
    code: "123456",
    confirmed: true,
    finishing: true,
  });

  rejectClaim(new Error("network down"));
  await waitFor(() => controller.getSnapshot().phase === "error");
  assert.equal(storedKey, "approved-recovery-key");
  assert.equal(controller.getSnapshot().verification, null);
  controller.cancelEnrollment();
  assert.equal(controller.getSnapshot().phase, "error");

  controller.retry();
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(enrollCalls, 2);
});

test("never says another device approved this one when the server answers first device", async () => {
  let enrollCalls = 0;
  let resolveClaim;
  let storedKey = null;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => storedKey,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        storedKey = recoveryKey;
      },
      enrollDevice: async (_session, _device, attempt) => {
        enrollCalls += 1;
        if (enrollCalls > 1) return { status: "first_device" };
        attempt.approval = {
          requestId: "request-1",
          approverPublicKey: "P".repeat(43),
          code: "123456",
          confirmed: false,
        };
        return {
          status: "pending",
          verification: { code: "123456", confirmed: false },
        };
      },
      claimIdentity: () =>
        new Promise((resolve) => {
          resolveClaim = resolve;
        }),
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  const verifications = [];
  controller.subscribe(() => {
    verifications.push(controller.getSnapshot().verification);
  });
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "approval_pending");

  controller.confirmEnrollmentCode("123456");
  await waitFor(() => resolveClaim !== undefined);
  assert.equal(controller.getSnapshot().phase, "starting");
  assert.equal(controller.getSnapshot().verification, null);

  resolveClaim();
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(storedKey, "generated-recovery-key");
  assert.ok(verifications.some((verification) => verification !== null));
  assert.ok(verifications.every((verification) => !verification?.finishing));
});

test("does not leave a stale poll interval after re-activation", async () => {
  let nextTimerId = 0;
  const intervals = new Map();
  const timeouts = new Map();
  const timers = {
    setInterval: (callback) => {
      nextTimerId += 1;
      intervals.set(nextTimerId, callback);
      return nextTimerId;
    },
    clearInterval: (id) => {
      intervals.delete(id);
    },
    setTimeout: (callback) => {
      nextTimerId += 1;
      timeouts.set(nextTimerId, callback);
      return nextTimerId;
    },
    clearTimeout: (id) => {
      timeouts.delete(id);
    },
  };
  let statusCalls = 0;
  let resolveFirstStatus;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => {
        statusCalls += 1;
        if (statusCalls === 1) {
          return await new Promise((resolve) => {
            resolveFirstStatus = resolve;
          });
        }
        return status;
      },
    }),
    5_000,
    0,
    timers,
  );
  controller.activate(session);
  await waitFor(() => resolveFirstStatus !== undefined);

  controller.activate({ ...session, accessToken: "refreshed-token" });
  resolveFirstStatus(status);
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(intervals.size, 1);

  controller.suspend();
  await waitFor(() => controller.getSnapshot().phase === "inactive");
  assert.equal(intervals.size, 0);
});

test("stops native sync when the account lifecycle ends", async () => {
  let stopCount = 0;
  const controller = new MobileSyncController(
    dependencies({
      stop: async () => {
        stopCount += 1;
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  controller.suspend();
  await waitFor(() => stopCount === 2);
  assert.equal(controller.getSnapshot().phase, "inactive");
  assert.equal(controller.getSnapshot().accountUserId, session.accountUserId);
  assert.equal(controller.getSnapshot().hasRecoveryKey, true);
});

test("preserves enrollment only for same-account restarts", async () => {
  const controller = new MobileSyncController(dependencies(), 0, 0);
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  controller.suspend();
  assert.deepEqual(
    {
      phase: controller.getSnapshot().phase,
      accountUserId: controller.getSnapshot().accountUserId,
      hasRecoveryKey: controller.getSnapshot().hasRecoveryKey,
    },
    {
      phase: "inactive",
      accountUserId: "user-123",
      hasRecoveryKey: true,
    },
  );

  controller.activate({ ...session, accessToken: "refreshed-token" });
  assert.equal(controller.getSnapshot().hasRecoveryKey, true);

  controller.activate({ ...session, accountUserId: "user-456" });
  assert.equal(controller.getSnapshot().accountUserId, "user-456");
  assert.equal(controller.getSnapshot().hasRecoveryKey, false);
});

test("coalesces foreground and manual sync requests while one is active", async () => {
  let syncCount = 0;
  let finishSync;
  const controller = new MobileSyncController(
    dependencies({
      syncNow: async () => {
        syncCount += 1;
        await new Promise((resolve) => {
          finishSync = resolve;
        });
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  const foregroundSync = controller.syncNow();
  const manualSync = controller.syncNow();
  await waitFor(() => finishSync !== undefined);
  assert.equal(syncCount, 1);
  assert.equal(controller.getSnapshot().syncingNow, true);

  let manualSettled = false;
  void manualSync.then(() => {
    manualSettled = true;
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(manualSettled, false);

  finishSync();
  await Promise.all([foregroundSync, manualSync]);
  assert.equal(manualSettled, true);
  assert.equal(controller.getSnapshot().syncingNow, false);
});

test("sync-now waits for the queued replica round to record a result", async () => {
  let statusCalls = 0;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => {
        statusCalls += 1;
        return statusCalls >= 4 ? { ...status, last_sync_at_ms: 5678 } : status;
      },
    }),
    0,
    0,
    undefined,
    { intervalMs: 0, timeoutMs: 5_000 },
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  await controller.syncNow();
  assert.equal(controller.getSnapshot().lastSyncAtMs, 5678);
  assert.equal(controller.getSnapshot().syncingNow, false);
});

test("re-activation does not hand the new session a stale in-flight sync", async () => {
  let syncCount = 0;
  let finishFirstSync;
  const controller = new MobileSyncController(
    dependencies({
      syncNow: async () => {
        syncCount += 1;
        if (syncCount === 1) {
          await new Promise((resolve) => {
            finishFirstSync = resolve;
          });
        }
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  const staleSync = controller.syncNow();
  await waitFor(() => finishFirstSync !== undefined);

  controller.activate({ ...session, accountUserId: "user-2" });
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(controller.getSnapshot().syncingNow, false);

  await controller.syncNow();
  assert.equal(syncCount, 2);
  assert.equal(controller.getSnapshot().syncingNow, false);

  finishFirstSync();
  await staleSync;
  assert.equal(controller.getSnapshot().syncingNow, false);
});

test("configures sync with a recovery key entered while waiting for approval", async () => {
  let saved = null;
  let claimedKeyId;
  let bootstrapKey;
  const enteredKey = `anarlog-e2ee-v1:${"E".repeat(43)}`;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      enrollDevice: async () => ({ status: "pending", verification: null }),
      inspectRecoveryKey: async (recoveryKey) => {
        if (recoveryKey !== enteredKey) throw new Error("invalid key");
        return {
          keyId: "ENTEREDKEYIDENTITY0000",
          memberPublicKey: "A".repeat(43),
        };
      },
      claimIdentity: async (_session, keyId) => {
        claimedKeyId = keyId;
      },
      bootstrap: async (_session, recoveryKey) => {
        bootstrapKey = recoveryKey;
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
    0,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "approval_pending");

  await assert.rejects(controller.enterRecoveryKey("not-a-recovery-key"));
  await controller.enterRecoveryKey(` ${enteredKey}\n`);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  assert.equal(saved, enteredKey);
  assert.equal(claimedKeyId, "ENTEREDKEYIDENTITY0000");
  assert.equal(bootstrapKey, enteredKey);
  controller.suspend();
});

test("retains the first-device key when the claim response is lost", async () => {
  let saved = null;
  let bootstrapKey;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_account, key) => {
        saved = key;
      },
      deleteRecoveryKey: async () => {
        saved = null;
      },
      claimIdentity: async () => {
        throw new Error("response lost");
      },
      bootstrap: async (_session, key) => {
        bootstrapKey = key;
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "error");
  assert.equal(saved, "generated-recovery-key");
  controller.retry();
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(bootstrapKey, "generated-recovery-key");
  controller.suspend();
});

test("sync activity stays bounded and excludes credentials across account changes", async () => {
  let failing = true;
  const controller = new MobileSyncController(
    dependencies({
      syncNow: async () => {
        if (failing)
          throw new Error(
            "E2EE witness request failed: Bearer secret-token https://private.example/note",
          );
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");
  await controller.syncNow();
  assert.ok(
    controller.getActivity().some((entry) => entry.status.errorMessage),
  );
  const serialized = JSON.stringify(controller.getActivity());
  for (const sensitive of [
    "secret-token",
    "private.example",
    session.accountUserId,
    "recovery-key",
  ]) {
    assert.equal(serialized.includes(sensitive), false);
  }
  failing = false;
  for (let attempt = 0; attempt < 30; attempt += 1) await controller.syncNow();
  assert.equal(controller.getActivity().length, 50);
  assert.equal(controller.getActivity()[0].status.errorMessage, null);

  controller.activate({ ...session, accountUserId: "another-user" });
  assert.equal(controller.getActivity().length, 1);
  assert.equal(controller.getActivity()[0].status.phase, "starting");
  await waitFor(() => controller.getSnapshot().phase === "ready");
  controller.suspend();
});

test("sync activity records later background successes without duplicating unchanged polls", async () => {
  let poll;
  let lastSyncAtMs = 1000;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => ({ ...status, last_sync_at_ms: lastSyncAtMs }),
    }),
    5000,
    0,
    {
      setInterval: (callback) => {
        poll = callback;
        return 1;
      },
      clearInterval: () => {},
      setTimeout,
      clearTimeout,
    },
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().lastSyncAtMs === 1000);
  const initialCount = controller.getActivity().length;
  lastSyncAtMs = 2000;
  poll();
  await waitFor(() => controller.getSnapshot().lastSyncAtMs === 2000);
  assert.equal(controller.getActivity().length, initialCount + 1);
  assert.equal(controller.getActivity()[0].status.lastSyncAtMs, 2000);
  poll();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(controller.getActivity().length, initialCount + 1);
  controller.suspend();
});

test("JWT-rotation remount during recovered enrollment commits and consumes once with the refreshed token", async () => {
  let saved = null;
  let enrollCalls = 0;
  let resolveEnrollment;
  const claimedTokens = [];
  const consumedTokens = [];
  const bootstrappedTokens = [];

  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => saved,
      saveRecoveryKey: async (_accountUserId, recoveryKey) => {
        saved = recoveryKey;
      },
      deleteRecoveryKey: async () => {
        saved = null;
      },
      enrollDevice: async () => {
        enrollCalls += 1;
        return await new Promise((resolve) => {
          resolveEnrollment = resolve;
        });
      },
      claimIdentity: async (activeSession) => {
        claimedTokens.push(activeSession.accessToken);
      },
      bootstrap: async (activeSession) => {
        bootstrappedTokens.push(activeSession.accessToken);
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );

  controller.activate(session);
  await waitFor(() => resolveEnrollment !== undefined);

  controller.suspend();
  controller.activate({ ...session, accessToken: "refreshed-token" });

  resolveEnrollment({
    status: "recovered",
    recoveryKey: "one-time-recovered-key",
    completeEnrollment: async (activeSession) => {
      consumedTokens.push(activeSession?.accessToken);
    },
  });

  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.equal(enrollCalls, 1);
  assert.equal(saved, "one-time-recovered-key");
  assert.deepEqual(claimedTokens, ["refreshed-token"]);
  assert.deepEqual(consumedTokens, ["refreshed-token"]);
  assert.deepEqual(bootstrappedTokens, ["refreshed-token"]);
  controller.suspend();
});

test("updating the access token in place rotates native credentials without re-running enrollment", async () => {
  let enrollCalls = 0;
  const bootstrappedTokens = [];
  const controller = new MobileSyncController(
    dependencies({
      enrollDevice: async () => {
        enrollCalls += 1;
        return { status: "first_device" };
      },
      bootstrap: async (activeSession) => {
        bootstrappedTokens.push(activeSession.accessToken);
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );

  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");

  controller.updateAccessToken({ ...session, accessToken: "rotated-token" });
  await waitFor(() => bootstrappedTokens.includes("rotated-token"));

  assert.equal(controller.getSnapshot().phase, "ready");
  assert.equal(enrollCalls, 0);
  assert.deepEqual(bootstrappedTokens, ["access-token", "rotated-token"]);
  controller.suspend();
});

test("original deactivation stops native sync after reauth recovery without affecting a newer mount", async () => {
  let stopCount = 0;
  const bootstrappedTokens = [];
  const controller = new MobileSyncController(
    dependencies({
      bootstrap: async (activeSession) => {
        bootstrappedTokens.push(activeSession.accessToken);
        if (activeSession.accessToken === "expired-token") {
          throw Object.assign(new Error("Unauthorized"), {
            code: "reauth_required",
          });
        }
        return "configured";
      },
      stop: async () => {
        stopCount += 1;
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );

  const deactivateFirst = controller.activate({
    ...session,
    accessToken: "expired-token",
  });
  await waitFor(() => controller.getSnapshot().phase === "reauth_required");

  controller.updateAccessToken({ ...session, accessToken: "fresh-token" });
  await waitFor(() => controller.getSnapshot().phase === "ready");
  assert.deepEqual(bootstrappedTokens, ["expired-token", "fresh-token"]);

  const stopsBeforeFirstDeactivate = stopCount;
  deactivateFirst();
  await waitFor(() => stopCount === stopsBeforeFirstDeactivate + 1);
  assert.equal(controller.getSnapshot().phase, "inactive");
  assert.equal(controller.getSnapshot().running, false);

  const deactivateSecond = controller.activate({
    ...session,
    accessToken: "fresh-token",
  });
  await waitFor(() => controller.getSnapshot().phase === "ready");

  const deactivateThird = controller.activate({
    ...session,
    accessToken: "newer-token",
  });
  await waitFor(
    () =>
      controller.getSnapshot().phase === "ready" &&
      bootstrappedTokens.at(-1) === "newer-token",
  );

  const stopsBeforeStaleCleanups = stopCount;
  deactivateFirst();
  deactivateSecond();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(controller.getSnapshot().phase, "ready");
  assert.equal(controller.getSnapshot().running, true);
  assert.equal(stopCount, stopsBeforeStaleCleanups);

  deactivateThird();
  await waitFor(() => stopCount === stopsBeforeStaleCleanups + 1);
  assert.equal(controller.getSnapshot().phase, "inactive");
});

test("superseded 401 during in-place token rotation does not block the queued latest token from staying ready", async () => {
  const bootstrappedTokens = [];
  const reportedErrors = [];
  let rejectT1;
  const controller = new MobileSyncController(
    dependencies({
      bootstrap: async (activeSession) => {
        bootstrappedTokens.push(activeSession.accessToken);
        if (activeSession.accessToken === "token-1") {
          return await new Promise((_resolve, reject) => {
            rejectT1 = reject;
          });
        }
        if (activeSession.accessToken === "token-3") {
          throw Object.assign(new Error("Unauthorized"), {
            code: "reauth_required",
          });
        }
        return "configured";
      },
      reportError: (error, operation) => {
        reportedErrors.push({ error, operation });
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );

  controller.activate({ ...session, accessToken: "token-0" });
  await waitFor(() => controller.getSnapshot().phase === "ready");

  controller.updateAccessToken({ ...session, accessToken: "token-1" });
  await waitFor(() => rejectT1 !== undefined);

  controller.updateAccessToken({ ...session, accessToken: "token-2" });
  rejectT1(
    Object.assign(new Error("Unauthorized"), { code: "reauth_required" }),
  );

  await waitFor(() => bootstrappedTokens.includes("token-2"));
  assert.equal(controller.getSnapshot().phase, "ready");
  assert.equal(controller.getSnapshot().running, true);
  assert.deepEqual(bootstrappedTokens, ["token-0", "token-1", "token-2"]);
  assert.equal(reportedErrors.length, 0);

  controller.updateAccessToken({ ...session, accessToken: "token-3" });
  await waitFor(() => controller.getSnapshot().phase === "reauth_required");
  assert.equal(reportedErrors.length, 1);
  assert.equal(reportedErrors[0].operation, "mobile_sync_token_refresh");
  controller.suspend();
});

test("a status poll that keeps failing reports once until it recovers", async () => {
  const reported = [];
  const results = [];
  let poll;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => {
        if (results.shift() === "fail") throw new Error("status read failed");
        return status;
      },
      reportError: (_error, operation) => reported.push(operation),
    }),
    5_000,
    0,
    {
      setInterval: (callback) => {
        poll = callback;
        return 1;
      },
      clearInterval: () => {},
      setTimeout,
      clearTimeout,
    },
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => poll !== undefined);

  results.push("fail", "fail", "fail", "ok", "fail");
  while (results.length > 0) {
    poll();
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.deepEqual(reported, ["mobile_sync_status", "mobile_sync_status"]);
  controller.suspend();
});

test("approval polling that keeps failing reports once until a poll gets an answer", async () => {
  const reported = [];
  const answers = ["pending", "fail", "fail", "fail", "pending", "fail"];
  let approvalPoll = null;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => null,
      enrollDevice: async () => {
        if (answers.shift() === "fail") {
          throw new Error("enrollment poll failed");
        }
        return { status: "pending", verification: null };
      },
      reportError: (_error, operation) => reported.push(operation),
    }),
    0,
    0,
    {
      setInterval,
      clearInterval,
      setTimeout: (callback) => {
        approvalPoll = callback;
        return 1;
      },
      clearTimeout: () => {},
    },
    instantSettle,
    3_000,
  );
  controller.activate(session);
  while (answers.length > 0) {
    await waitFor(() => approvalPoll !== null);
    const poll = approvalPoll;
    approvalPoll = null;
    poll();
  }
  await waitFor(() => approvalPoll !== null);
  assert.deepEqual(reported, [
    "mobile_sync_enrollment_poll",
    "mobile_sync_enrollment_poll",
  ]);
  controller.suspend();
});

test("expected sync answers such as not_entitled set their phase without an error report", async () => {
  for (const [code, phase, reported] of [
    ["not_entitled", "not_entitled", []],
    ["upgrade_required", "error", []],
    ["unavailable", "error", ["mobile_sync_start"]],
  ]) {
    const operations = [];
    const controller = new MobileSyncController(
      dependencies({
        bootstrap: async () => {
          throw Object.assign(new Error(code), { code });
        },
        reportError: (_error, operation) => operations.push(operation),
      }),
      0,
      0,
      undefined,
      instantSettle,
    );
    controller.activate(session);
    await waitFor(() => controller.getSnapshot().phase === phase);
    assert.deepEqual(operations, reported, code);
    controller.suspend();
  }
});

test("approval polling asks the server again without stopping native sync each time", async () => {
  let stops = 0;
  let enrollCalls = 0;
  let approvalPoll = null;
  const controller = new MobileSyncController(
    dependencies({
      readRecoveryKey: async () => null,
      enrollDevice: async () => {
        enrollCalls += 1;
        return { status: "pending", verification: null };
      },
      stop: async () => {
        stops += 1;
      },
    }),
    0,
    0,
    {
      setInterval,
      clearInterval,
      setTimeout: (callback) => {
        approvalPoll = callback;
        return 1;
      },
      clearTimeout: () => {},
    },
    instantSettle,
    3_000,
  );
  controller.activate(session);
  for (let poll = 0; poll < 3; poll += 1) {
    await waitFor(() => approvalPoll !== null);
    const next = approvalPoll;
    approvalPoll = null;
    next();
  }
  await waitFor(() => approvalPoll !== null);
  assert.equal(enrollCalls, 4);
  assert.equal(stops, 1);
  assert.equal(controller.getSnapshot().phase, "approval_pending");
  controller.suspend();
});

test("a status answer that lands after a token refresh fails does not report ready again", async () => {
  let poll;
  let resolveStatus;
  let statusCalls = 0;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => {
        statusCalls += 1;
        if (statusCalls === 1) return status;
        return await new Promise((resolve) => {
          resolveStatus = resolve;
        });
      },
      bootstrap: async (activeSession) =>
        activeSession.accessToken === "rotated-token"
          ? "account_mismatch"
          : "configured",
    }),
    5_000,
    0,
    {
      setInterval: (callback) => {
        poll = callback;
        return 1;
      },
      clearInterval: () => {},
      setTimeout,
      clearTimeout,
    },
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => poll !== undefined);
  poll();
  await waitFor(() => resolveStatus !== undefined);

  controller.updateAccessToken({ ...session, accessToken: "rotated-token" });
  await waitFor(() => controller.getSnapshot().phase === "account_mismatch");
  resolveStatus(status);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(controller.getSnapshot().phase, "account_mismatch");
  assert.equal(controller.getSnapshot().running, false);
  controller.suspend();
});

test("the sync lifecycle moves through its states only on the expected events", async () => {
  const { nextSyncLifecycle } = await import("./controller.ts");
  const attempt = { nonce: null, approval: null, cancelled: false };
  const freshAttempt = { nonce: null, approval: null, cancelled: false };
  const rotated = { ...session, accessToken: "rotated-token" };
  const code = { code: "123456", confirmed: false };
  const base = { activationOwner: 1, generation: 4, session, attempt };
  const inactive = { state: "inactive", generation: 4 };
  const starting = (stage, extra = {}) => ({
    ...base,
    state: "starting",
    stage,
    pendingTokenRefresh: false,
    hasRecoveryKey: false,
    ...extra,
  });
  const approval = (stage, verification = null, extra = {}) => ({
    ...base,
    state: "approval_pending",
    stage,
    verification,
    ...extra,
  });
  const ready = { ...base, state: "ready" };
  const failed = (phase, extra = {}) => ({
    ...base,
    state: "failed",
    phase,
    hasRecoveryKey: false,
    errorMessage: null,
    ...extra,
  });
  const start = {
    type: "start",
    activationOwner: 2,
    session: rotated,
    attempt: freshAttempt,
    hasRecoveryKey: true,
  };
  const started = {
    state: "starting",
    activationOwner: 2,
    generation: 5,
    session: rotated,
    attempt: freshAttempt,
    stage: "stopping_previous",
    pendingTokenRefresh: false,
    hasRecoveryKey: true,
  };
  const fail = (phase, hasRecoveryKey) => ({
    type: "fail",
    generation: 4,
    phase,
    hasRecoveryKey,
  });

  for (const [name, from, event, expected] of [
    ["activation starts a new generation", inactive, start, started],
    ["a restart supersedes a failure", failed("error"), start, started],
    ["a restart supersedes approval", approval("polling"), start, started],
    [
      "suspending ends the lifecycle",
      ready,
      { type: "suspend" },
      { state: "inactive", generation: 5 },
    ],
    [
      "a token refresh during bootstrap asks for another round",
      starting("bootstrapping"),
      { type: "token", session: rotated },
      starting("bootstrapping", {
        session: rotated,
        pendingTokenRefresh: true,
      }),
    ],
    [
      "a token refresh while ready only replaces the session",
      ready,
      { type: "token", session: rotated },
      { ...ready, session: rotated },
    ],
    [
      "a token refresh while inactive is ignored",
      inactive,
      { type: "token", session: rotated },
      inactive,
    ],
    [
      "an approval poll keeps waiting under a new generation",
      approval("waiting", code),
      { type: "poll" },
      approval("polling", code, { generation: 5 }),
    ],
    [
      "a second poll while one is in flight is ignored",
      approval("polling"),
      { type: "poll" },
      approval("polling"),
    ],
    [
      "confirming the code marks it confirmed",
      approval("polling", code),
      { type: "confirm", code: "123456" },
      approval("polling", { code: "123456", confirmed: true }),
    ],
    [
      "confirming outside approval is ignored",
      ready,
      { type: "confirm", code: "123456" },
      ready,
    ],
    [
      "cancelling approval fails under a new generation",
      approval("polling", code),
      { type: "cancel" },
      failed("approval_cancelled", { generation: 5 }),
    ],
    [
      "cancelling after the key commit starts is ignored",
      approval("committing", code),
      { type: "cancel" },
      approval("committing", code),
    ],
    [
      "cancelling outside approval is ignored",
      starting("committing_enrollment"),
      { type: "cancel" },
      starting("committing_enrollment"),
    ],
    [
      "a completion from an earlier generation is ignored",
      starting("reading_key"),
      { type: "stage", generation: 3, stage: "enrolling" },
      starting("reading_key"),
    ],
    [
      "entering bootstrap clears a pending token refresh",
      starting("committing_enrollment", { pendingTokenRefresh: true }),
      { type: "stage", generation: 4, stage: "bootstrapping" },
      starting("bootstrapping"),
    ],
    [
      "starting stages do not apply while waiting for approval",
      approval("polling"),
      { type: "stage", generation: 4, stage: "enrolling" },
      approval("polling"),
    ],
    [
      "a recovered key commits while approval stays on screen",
      approval("polling", code),
      { type: "commit", generation: 4, firstDevice: false },
      approval("committing", code),
    ],
    [
      "a first-device answer replaces a shown code with starting",
      approval("polling", code),
      { type: "commit", generation: 4, firstDevice: true },
      starting("committing_enrollment"),
    ],
    [
      "a first-device answer without a code keeps approval on screen",
      approval("polling"),
      { type: "commit", generation: 4, firstDevice: true },
      approval("committing"),
    ],
    [
      "a commit during a start moves to committing",
      starting("enrolling", { hasRecoveryKey: true }),
      { type: "commit", generation: 4, firstDevice: false },
      starting("committing_enrollment", { hasRecoveryKey: true }),
    ],
    [
      "a pending enrollment waits for approval",
      starting("enrolling", { hasRecoveryKey: true }),
      { type: "approval", generation: 4, verification: code },
      approval("waiting", code),
    ],
    [
      "a failed poll goes back to waiting",
      approval("polling", code),
      { type: "approval", generation: 4, verification: code },
      approval("waiting", code),
    ],
    [
      "a key in hand bootstraps",
      approval("committing", code),
      { type: "bootstrap", generation: 4 },
      starting("bootstrapping", { hasRecoveryKey: true }),
    ],
    [
      "a configured replica is ready",
      starting("bootstrapping", { hasRecoveryKey: true }),
      { type: "ready", generation: 4 },
      ready,
    ],
    [
      "ready only follows a start",
      approval("waiting"),
      { type: "ready", generation: 4 },
      approval("waiting"),
    ],
    [
      "a start failure keeps its phase, key and message",
      starting("bootstrapping", { hasRecoveryKey: true }),
      { type: "fail", generation: 4, phase: "error", errorMessage: "offline" },
      failed("error", { hasRecoveryKey: true, errorMessage: "offline" }),
    ],
    [
      "a failure while waiting for approval has no key",
      approval("committing", code),
      { type: "fail", generation: 4, phase: "error", errorMessage: "offline" },
      failed("error", { errorMessage: "offline" }),
    ],
    [
      "a denied enrollment drops a key shown before it",
      starting("enrolling", { hasRecoveryKey: true }),
      fail("approval_denied", false),
      failed("approval_denied"),
    ],
    [
      "a denied approval fails",
      approval("polling", code),
      fail("approval_denied", false),
      failed("approval_denied"),
    ],
    [
      "a token refresh failure leaves ready and keeps the key",
      ready,
      { type: "fail", generation: 4, phase: "account_mismatch" },
      failed("account_mismatch", { hasRecoveryKey: true }),
    ],
    [
      "inactive ignores lifecycle answers",
      inactive,
      fail("error", false),
      inactive,
    ],
  ]) {
    assert.deepEqual(nextSyncLifecycle(from, event), expected, name);
  }
});

test("a subscriber that suspends sync while it starts keeps native sync off", async () => {
  const bootstrapped = [];
  const controller = new MobileSyncController(
    dependencies({
      bootstrap: async (activeSession) => {
        bootstrapped.push(activeSession.accessToken);
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  let suspended = false;
  controller.subscribe(() => {
    if (!suspended && controller.getSnapshot().phase === "starting") {
      suspended = true;
      controller.suspend();
    }
  });
  controller.activate(session);
  for (let tick = 0; tick < 10; tick += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }

  assert.equal(suspended, true);
  assert.deepEqual(bootstrapped, []);
  assert.equal(controller.getSnapshot().phase, "inactive");
});

test("a manual sync status answer after a token refresh fails does not report ready again", async () => {
  let resolveStatus;
  let statusCalls = 0;
  const controller = new MobileSyncController(
    dependencies({
      getStatus: async () => {
        statusCalls += 1;
        if (statusCalls === 1) return status;
        return await new Promise((resolve) => {
          resolveStatus = resolve;
        });
      },
      bootstrap: async (activeSession) =>
        activeSession.accessToken === "rotated-token"
          ? "account_mismatch"
          : "configured",
    }),
    0,
    0,
    undefined,
    { intervalMs: 0, timeoutMs: 5_000 },
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");
  const manualSync = controller.syncNow();
  await waitFor(() => resolveStatus !== undefined);

  controller.updateAccessToken({ ...session, accessToken: "rotated-token" });
  await waitFor(() => controller.getSnapshot().phase === "account_mismatch");
  resolveStatus({ ...status, last_sync_at_ms: 5678 });
  await manualSync;

  assert.equal(controller.getSnapshot().phase, "account_mismatch");
  assert.equal(controller.getSnapshot().running, false);
  controller.suspend();
});

test("a manual sync that fails after a token refresh fails keeps the refresh error", async () => {
  let rejectSync;
  const controller = new MobileSyncController(
    dependencies({
      syncNow: () =>
        new Promise((_resolve, reject) => {
          rejectSync = reject;
        }),
      bootstrap: async (activeSession) => {
        if (activeSession.accessToken === "rotated-token") {
          throw new Error("refresh failed");
        }
        return "configured";
      },
    }),
    0,
    0,
    undefined,
    instantSettle,
  );
  controller.activate(session);
  await waitFor(() => controller.getSnapshot().phase === "ready");
  const manualSync = controller.syncNow();
  await waitFor(() => rejectSync !== undefined);

  controller.updateAccessToken({ ...session, accessToken: "rotated-token" });
  await waitFor(() => controller.getSnapshot().phase === "error");
  rejectSync(new Error("sync failed"));
  await manualSync;

  assert.equal(controller.getSnapshot().phase, "error");
  assert.equal(controller.getSnapshot().errorMessage, "refresh failed");
  controller.suspend();
});
