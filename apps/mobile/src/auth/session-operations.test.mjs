import assert from "node:assert/strict";
import test from "node:test";

import { AuthSessionMachine } from "./session-machine.ts";
import { AuthSessionOperations } from "./session-operations.ts";

function fakeSession(userId, accessToken) {
  return {
    access_token: accessToken,
    refresh_token: `refresh-${accessToken}`,
    user: { id: userId, email: `${userId}@anarlog.test` },
  };
}

test("new session installation waits for account A's key removal and failing sign-out storage fallback so account B credentials are not wiped", async () => {
  const storageKey = "anarlog.auth.token";
  const storageMap = new Map([
    [storageKey, JSON.stringify(fakeSession("user-a", "token-a"))],
  ]);
  const events = [];
  let resolveSignOut;

  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  machine.commitStartupRestore(startupEpoch, {
    kind: "resolved",
    session: fakeSession("user-a", "token-a"),
  });

  const client = {
    auth: {
      async signOut() {
        events.push("sdk_sign_out_start");
        return await new Promise((resolve) => {
          resolveSignOut = resolve;
        });
      },
      stopAutoRefresh() {
        events.push("stop_auto_refresh");
      },
      async setSession({ access_token, refresh_token }) {
        events.push(`set_session:${access_token}`);
        const session = {
          access_token,
          refresh_token,
          user: { id: "user-b", email: "user-b@anarlog.test" },
        };
        storageMap.set(storageKey, JSON.stringify(session));
        const applied = machine.applyAuthStateChange("SIGNED_IN", session);
        if (applied.applied) {
          events.push(
            `state:${applied.state.status}:${applied.state.session?.user.id}`,
          );
        }
        return { data: { session }, error: null };
      },
    },
  };

  const operations = new AuthSessionOperations({
    machine,
    client,
    storage: {
      async removeItem(key) {
        events.push("storage_remove");
        storageMap.delete(key);
      },
    },
    storageKey,
    onStateChange(state) {
      events.push(`state:${state.status}:${state.session?.user.id ?? "none"}`);
    },
    onSignOutStarted() {
      events.push("suspend_sync");
    },
    onNeedsStartupRestore() {},
    onSetSessionError() {},
    onSignOutError() {
      events.push("sign_out_error");
    },
    onStorageClearError() {},
    async removeDeviceKeys(accountUserId, { recovery }) {
      events.push(`remove_keys:${accountUserId}:${recovery}`);
    },
    onDeviceKeyRemovalError() {},
  });

  // Sign out of account A: in-memory state and sync suspend synchronously
  // while the SDK logout call stays in flight.
  const signOutPromise = operations.signOut();
  assert.equal(machine.getState().status, "signed_out");
  assert.deepEqual(events.slice(0, 2), [
    "state:signed_out:none",
    "suspend_sync",
  ]);

  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(resolveSignOut);

  // User immediately signs into account B before A's failing signOut returns.
  const installPromise = operations.installDeepLinkSession(
    "token-b",
    "refresh-token-b",
  );
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(events.includes("set_session:token-b"), false);

  // Account A's signOut fails and runs its local storage fallback cleanup.
  resolveSignOut({ error: new Error("network timeout") });

  const [, installed] = await Promise.all([signOutPromise, installPromise]);
  assert.equal(installed, true);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-b");
  assert.equal(
    JSON.parse(storageMap.get(storageKey) ?? "null")?.access_token,
    "token-b",
  );
  assert.ok(
    events.indexOf("storage_remove") < events.indexOf("set_session:token-b"),
  );
  assert.ok(
    events.indexOf("stop_auto_refresh") < events.indexOf("set_session:token-b"),
  );
  assert.ok(
    events.indexOf("remove_keys:user-a:false") >= 0 &&
      events.indexOf("remove_keys:user-a:false") <
        events.indexOf("set_session:token-b"),
  );
});

test("sign-out triggered while a deep-link session installation is pending cancels it without persisting stale credentials", async () => {
  const storageKey = "anarlog.auth.token";
  const storageMap = new Map();
  let resolveFirstSignOut;
  let setSessionCalls = 0;

  const machine = new AuthSessionMachine();
  const client = {
    auth: {
      async signOut() {
        if (!resolveFirstSignOut) {
          return await new Promise((resolve) => {
            resolveFirstSignOut = resolve;
          });
        }
        return { error: null };
      },
      stopAutoRefresh() {},
      async setSession() {
        setSessionCalls += 1;
        return {
          data: { session: fakeSession("user-b", "token-b") },
          error: null,
        };
      },
    },
  };

  const operations = new AuthSessionOperations({
    machine,
    client,
    storage: {
      async removeItem(key) {
        storageMap.delete(key);
      },
    },
    storageKey,
    onStateChange() {},
    onSignOutStarted() {},
    onNeedsStartupRestore() {},
    onSetSessionError() {},
    onSignOutError() {},
    onStorageClearError() {},
    async removeDeviceKeys() {},
    onDeviceKeyRemovalError() {},
  });

  const firstSignOut = operations.signOut();
  await new Promise((resolve) => setImmediate(resolve));

  const pendingInstall = operations.installDeepLinkSession(
    "token-b",
    "refresh-token-b",
  );
  const secondSignOut = operations.signOut();

  resolveFirstSignOut({ error: null });
  const [, installed] = await Promise.all([
    firstSignOut,
    pendingInstall,
    secondSignOut,
  ]);
  assert.equal(installed, false);
  assert.equal(setSessionCalls, 0);
  assert.equal(machine.getState().status, "signed_out");
  assert.equal(storageMap.has(storageKey), false);
});

test("duplicate SDK SIGNED_OUT events during a draining logout do not discard a waiting browser sign-in", async () => {
  const storageKey = "anarlog.auth.token";
  const storageMap = new Map([
    [storageKey, JSON.stringify(fakeSession("user-a", "token-a"))],
  ]);
  const events = [];
  let resolveFirstSignOut;

  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  machine.commitStartupRestore(startupEpoch, {
    kind: "resolved",
    session: fakeSession("user-a", "token-a"),
  });

  const client = {
    auth: {
      async signOut() {
        events.push("sdk_sign_out_start");
        await new Promise((resolve) => {
          resolveFirstSignOut = resolve;
        });
        storageMap.delete(storageKey);
        const sdkEvent = machine.applyAuthStateChange("SIGNED_OUT", null);
        assert.equal(sdkEvent.applied, false);
        events.push("sdk_sign_out_emitted");
        return { error: null };
      },
      stopAutoRefresh() {},
      async setSession({ access_token, refresh_token }) {
        events.push(`set_session:${access_token}`);
        const session = {
          access_token,
          refresh_token,
          user: { id: "user-b", email: "user-b@anarlog.test" },
        };
        storageMap.set(storageKey, JSON.stringify(session));
        const applied = machine.applyAuthStateChange("SIGNED_IN", session);
        if (applied.applied) {
          events.push(
            `state:${applied.state.status}:${applied.state.session?.user.id}`,
          );
        }
        return { data: { session }, error: null };
      },
    },
  };

  const operations = new AuthSessionOperations({
    machine,
    client,
    storage: {
      async removeItem(key) {
        storageMap.delete(key);
      },
    },
    storageKey,
    onStateChange(state) {
      events.push(`state:${state.status}:${state.session?.user.id ?? "none"}`);
    },
    onSignOutStarted() {},
    onNeedsStartupRestore() {},
    onSetSessionError() {},
    onSignOutError() {},
    onStorageClearError() {},
    async removeDeviceKeys() {},
    onDeviceKeyRemovalError() {},
  });

  const firstSignOut = operations.signOut();
  const signOutEpoch = machine.getSignOutEpoch();
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(resolveFirstSignOut);

  const waitingInstall = operations.installDeepLinkSession(
    "token-b",
    "refresh-token-b",
  );
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(events.includes("set_session:token-b"), false);

  // First SDK SIGNED_OUT from a failing in-flight refresh before the queued
  // local signOut emits its own SIGNED_OUT.
  const refreshSignOut = machine.applyAuthStateChange("SIGNED_OUT", null);
  assert.equal(refreshSignOut.applied, false);
  assert.equal(machine.getSignOutEpoch(), signOutEpoch);

  resolveFirstSignOut();
  const [, installed] = await Promise.all([firstSignOut, waitingInstall]);

  assert.equal(installed, true);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-b");
  assert.equal(
    JSON.parse(storageMap.get(storageKey) ?? "null")?.access_token,
    "token-b",
  );
  assert.ok(
    events.indexOf("sdk_sign_out_emitted") <
      events.indexOf("set_session:token-b"),
  );
});

test("sign-out triggered while setSession is actively in flight runs afterward and clears credentials written by setSession", async () => {
  const storageKey = "anarlog.auth.token";
  const storageMap = new Map();
  const events = [];
  let resolveSetSession;

  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  machine.commitStartupRestore(startupEpoch, {
    kind: "resolved",
    session: null,
  });

  const client = {
    auth: {
      async signOut() {
        events.push("sdk_sign_out");
        storageMap.delete(storageKey);
        const applied = machine.applyAuthStateChange("SIGNED_OUT", null);
        assert.equal(applied.applied, false);
        return { error: null };
      },
      stopAutoRefresh() {
        events.push("stop_auto_refresh");
      },
      async setSession({ access_token, refresh_token }) {
        events.push("set_session_start");
        await new Promise((resolve) => {
          resolveSetSession = resolve;
        });
        const session = {
          access_token,
          refresh_token,
          user: { id: "user-b", email: "user-b@anarlog.test" },
        };
        storageMap.set(storageKey, JSON.stringify(session));
        events.push("set_session_persisted");
        const applied = machine.applyAuthStateChange("SIGNED_IN", session);
        assert.equal(applied.applied, false);
        return { data: { session }, error: null };
      },
    },
  };

  const operations = new AuthSessionOperations({
    machine,
    client,
    storage: {
      async removeItem(key) {
        events.push("storage_remove");
        storageMap.delete(key);
      },
    },
    storageKey,
    onStateChange(state) {
      events.push(`state:${state.status}:${state.session?.user.id ?? "none"}`);
    },
    onSignOutStarted() {
      events.push("suspend_sync");
    },
    onNeedsStartupRestore() {},
    onSetSessionError() {},
    onSignOutError() {},
    onStorageClearError() {},
    async removeDeviceKeys() {},
    onDeviceKeyRemovalError() {},
  });

  const installPromise = operations.installDeepLinkSession(
    "token-b",
    "refresh-token-b",
  );
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(resolveSetSession);
  assert.deepEqual(events, ["set_session_start"]);

  // User signs out while setSession is actively in flight.
  const signOutPromise = operations.signOut();
  assert.equal(machine.getState().status, "signed_out");
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(events.includes("sdk_sign_out"), false);

  // In-flight setSession finishes and writes credentials; queued signOut must
  // execute afterward and wipe them.
  resolveSetSession();
  const [installed] = await Promise.all([installPromise, signOutPromise]);

  assert.equal(installed, false);
  assert.equal(machine.getState().status, "signed_out");
  assert.equal(machine.getState().session, null);
  assert.equal(storageMap.has(storageKey), false);
  assert.equal(events.includes("state:signed_in:user-b"), false);
  assert.ok(
    events.indexOf("set_session_persisted") < events.indexOf("sdk_sign_out"),
  );
});

test("sign-out during the sign-in code exchange cancels the session install", async () => {
  let setSessionCalls = 0;
  const machine = new AuthSessionMachine();
  const operations = new AuthSessionOperations({
    machine,
    client: {
      auth: {
        async signOut() {
          return { error: null };
        },
        stopAutoRefresh() {},
        async setSession() {
          setSessionCalls += 1;
          return {
            data: { session: fakeSession("user-a", "token-a") },
            error: null,
          };
        },
      },
    },
    storage: { async removeItem() {} },
    storageKey: "anarlog.auth.token",
    onStateChange() {},
    onSignOutStarted() {},
    onNeedsStartupRestore() {},
    onSetSessionError() {},
    onSignOutError() {},
    onStorageClearError() {},
    async removeDeviceKeys() {},
    onDeviceKeyRemovalError() {},
  });

  const signOutEpoch = operations.signOutEpoch();
  await operations.signOut();
  const installed = await operations.installDeepLinkSession(
    "token-a",
    "refresh-token-a",
    signOutEpoch,
  );

  assert.equal(installed, false);
  assert.equal(setSessionCalls, 0);
  assert.equal(machine.getState().status, "signed_out");
});
