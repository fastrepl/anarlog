import assert from "node:assert/strict";
import test from "node:test";

import { AuthSessionMachine } from "./session-machine.ts";

function fakeSession(userId, accessToken) {
  return {
    access_token: accessToken,
    refresh_token: `refresh-${accessToken}`,
    user: { id: userId, email: `${userId}@anarlog.test` },
  };
}

test("stale startup getSession does not clobber or clear a newer deep-link setSession", () => {
  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  assert.equal(machine.getState().status, "loading");

  const signOutEpoch = machine.beginDeepLinkSignIn();
  // While deep-link setSession is in flight, a fatal startup getSession error
  // must not clear storage or transition to signed_out.
  assert.equal(machine.canApplyStartupRestore(startupEpoch), false);

  const fresh = fakeSession("user-fresh", "token-fresh");
  const signedIn = machine.finishDeepLinkSignIn(signOutEpoch, {
    ok: true,
    session: fresh,
  });
  assert.equal(signedIn.applied, true);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.access_token, "token-fresh");

  // Late startup getSession results (null, stale session, or fatal error) are rejected.
  const staleNull = machine.commitStartupRestore(startupEpoch, {
    kind: "resolved",
    session: null,
  });
  assert.equal(staleNull.applied, false);
  const staleFatal = machine.commitStartupRestore(startupEpoch, {
    kind: "fatal_error",
  });
  assert.equal(staleFatal.applied, false);
  const staleFallback = machine.commitStartupRestore(startupEpoch, {
    kind: "persisted_fallback",
    session: fakeSession("user-old", "token-old"),
  });
  assert.equal(staleFallback.applied, false);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-fresh");
});

test("failed deep-link sign-in after suppressing startup restore requests a fresh restore instead of wedging in loading", () => {
  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  const signOutEpoch = machine.beginDeepLinkSignIn();

  assert.equal(machine.canApplyStartupRestore(startupEpoch), false);
  machine.discardSuppressedStartupRestore(startupEpoch);

  const failed = machine.finishDeepLinkSignIn(signOutEpoch, { ok: false });
  assert.equal(failed.applied, false);
  assert.equal(failed.needsStartupRestore, true);
  assert.equal(machine.getState().status, "loading");

  const retryEpoch = machine.beginStartupRestore();
  const resolved = machine.commitStartupRestore(retryEpoch, {
    kind: "resolved",
    session: null,
  });
  assert.equal(resolved.applied, true);
  assert.equal(machine.getState().status, "signed_out");
});

test("offline persisted fallback and stale auth events do not resurrect an explicit signOut", () => {
  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();

  // Offline INITIAL_SESSION(null) while startup getSession is pending must not
  // prematurely block offline fallback.
  assert.equal(
    machine.applyAuthStateChange("INITIAL_SESSION", null).applied,
    false,
  );
  assert.equal(machine.canApplyStartupRestore(startupEpoch), true);

  // Explicit signOut advances the auth epoch before readPersistedSession resolves.
  machine.beginSignOut();
  assert.equal(machine.getState().status, "signed_out");

  const oldSession = fakeSession("user-1", "token-1");
  assert.equal(
    machine.commitStartupRestore(startupEpoch, {
      kind: "persisted_fallback",
      session: oldSession,
    }).applied,
    false,
  );
  assert.equal(
    machine.applyAuthStateChange("INITIAL_SESSION", oldSession).applied,
    false,
  );
  assert.equal(
    machine.applyAuthStateChange("TOKEN_REFRESHED", oldSession).applied,
    false,
  );
  assert.equal(machine.getState().status, "signed_out");
  assert.equal(machine.getState().session, null);
});

test("offline persisted fallback restores a session when no signOut occurred, and billing refresh respects signOutEpoch", () => {
  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  const persisted = fakeSession("user-1", "token-persisted");

  const restored = machine.commitStartupRestore(startupEpoch, {
    kind: "persisted_fallback",
    session: persisted,
  });
  assert.equal(restored.applied, true);
  assert.equal(machine.getState().status, "signed_in");

  const guard = machine.captureRefreshGuard();
  assert.ok(guard);
  machine.beginSignOut();
  assert.equal(
    machine.commitTokenRefresh(guard, fakeSession("user-1", "token-refreshed"))
      .applied,
    false,
  );
  assert.equal(machine.getState().status, "signed_out");
});

test("pre-sign-out deep-link handoff is rejected even when setSession emits TOKEN_REFRESHED or SIGNED_IN", () => {
  const machine = new AuthSessionMachine();
  const handoffEpoch = machine.beginDeepLinkSignIn();

  machine.beginSignOut();
  assert.equal(machine.getState().status, "signed_out");

  const staleSession = fakeSession("user-stale", "token-stale");
  assert.equal(machine.applyAuthStateChange("SIGNED_OUT", null).applied, false);
  assert.equal(
    machine.applyAuthStateChange("TOKEN_REFRESHED", staleSession).applied,
    false,
  );
  assert.equal(
    machine.applyAuthStateChange("SIGNED_IN", staleSession).applied,
    false,
  );
  assert.equal(
    machine.finishDeepLinkSignIn(handoffEpoch, {
      ok: true,
      session: staleSession,
    }).applied,
    false,
  );
  assert.equal(machine.getState().status, "signed_out");
  assert.equal(machine.getState().session, null);
});

test("post-sign-out deep-link handoff with late SIGNED_OUT and expired-token TOKEN_REFRESHED commits cleanly", () => {
  const machine = new AuthSessionMachine();
  const startupEpoch = machine.beginStartupRestore();
  machine.commitStartupRestore(startupEpoch, {
    kind: "resolved",
    session: fakeSession("user-a", "token-a"),
  });

  machine.beginSignOut();
  const signOutEpoch = machine.getSignOutEpoch();
  assert.equal(machine.getState().status, "signed_out");

  // Handoff starts after beginSignOut while duplicate SDK SIGNED_OUT callbacks
  // (e.g. a failed in-flight refresh plus the queued local signOut) arrive for
  // that same sign-out.
  const handoffEpoch = machine.beginDeepLinkSignIn();
  assert.equal(machine.applyAuthStateChange("SIGNED_OUT", null).applied, false);
  assert.equal(machine.applyAuthStateChange("SIGNED_OUT", null).applied, false);
  assert.equal(machine.getSignOutEpoch(), signOutEpoch);

  // Expired access tokens cause setSession to emit TOKEN_REFRESHED rather than
  // SIGNED_IN while the machine is still signed_out.
  const refreshedB = fakeSession("user-b", "token-b-refreshed");
  const refreshed = machine.applyAuthStateChange("TOKEN_REFRESHED", refreshedB);
  assert.equal(refreshed.applied, true);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-b");
  assert.equal(machine.getState().session?.access_token, "token-b-refreshed");

  const finished = machine.finishDeepLinkSignIn(handoffEpoch, {
    ok: true,
    session: refreshedB,
  });
  assert.equal(finished.applied, false);
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-b");

  // Existing SIGNED_IN path and subsequent unsolicited SIGNED_OUT stay intact,
  // while duplicate SIGNED_OUT callbacks once already signed_out are absorbed.
  const nextSignOut = machine.applyAuthStateChange("SIGNED_OUT", null);
  assert.equal(nextSignOut.applied, true);
  assert.equal(machine.getState().status, "signed_out");
  const nextSignOutEpoch = machine.getSignOutEpoch();
  assert.equal(machine.applyAuthStateChange("SIGNED_OUT", null).applied, false);
  assert.equal(machine.getSignOutEpoch(), nextSignOutEpoch);

  const signedInC = fakeSession("user-c", "token-c");
  assert.equal(
    machine.applyAuthStateChange("SIGNED_IN", signedInC).applied,
    true,
  );
  assert.equal(machine.getState().status, "signed_in");
  assert.equal(machine.getState().session?.user.id, "user-c");
});
