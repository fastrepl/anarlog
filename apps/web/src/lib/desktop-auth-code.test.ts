import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";

import {
  type DesktopAuthCodeStore,
  issueDesktopAuthCode,
  pkceChallenge,
  redeemDesktopAuthCode,
} from "./desktop-auth-code.ts";

const tokens = {
  access_token: "header.payload.signature",
  refresh_token: "refresh-token-value",
};
const verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

function memoryStore() {
  const rows = new Map<
    string,
    { codeChallenge: string; sealedSession: Buffer }
  >();
  const store: DesktopAuthCodeStore = {
    async issue({ codeHash, codeChallenge, sealedSession }) {
      rows.set(codeHash.toString("hex"), { codeChallenge, sealedSession });
    },
    async redeem(codeHash) {
      const key = codeHash.toString("hex");
      const row = rows.get(key) ?? null;
      rows.delete(key);
      return row;
    },
  };
  return { rows, store };
}

test("computes the RFC 7636 S256 challenge", () => {
  assert.equal(
    pkceChallenge(verifier),
    "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
  );
});

test("a desktop auth code releases the session once, and only for the matching verifier", async () => {
  const { store } = memoryStore();
  const code = await issueDesktopAuthCode(
    store,
    tokens,
    pkceChallenge(verifier),
  );
  assert.match(code, /^[A-Za-z0-9_-]{43}$/);

  assert.deepEqual(await redeemDesktopAuthCode(store, code, verifier), tokens);
  assert.equal(await redeemDesktopAuthCode(store, code, verifier), null);
});

test("a wrong verifier burns the code without releasing the session", async () => {
  const { store } = memoryStore();
  const code = await issueDesktopAuthCode(
    store,
    tokens,
    pkceChallenge(verifier),
  );
  const otherVerifier = "x".repeat(43);

  assert.equal(await redeemDesktopAuthCode(store, code, otherVerifier), null);
  assert.equal(await redeemDesktopAuthCode(store, code, verifier), null);
  assert.equal(await redeemDesktopAuthCode(store, code, undefined), null);
});

test("the stored row can't be read or redeemed without the code", async () => {
  const { rows, store } = memoryStore();
  const code = await issueDesktopAuthCode(
    store,
    tokens,
    pkceChallenge(verifier),
  );
  const [[codeHash, row]] = [...rows];

  assert.equal(codeHash, createHash("sha256").update(code).digest("hex"));
  const sealed = row.sealedSession.toString("latin1");
  assert.equal(sealed.includes(tokens.access_token), false);
  assert.equal(sealed.includes(tokens.refresh_token), false);

  const guessed = "A".repeat(43);
  assert.equal(await redeemDesktopAuthCode(store, guessed, verifier), null);
});
