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

test("new session installation waits for failing sign-out storage fallback so account B credentials are not wiped", async () => {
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
