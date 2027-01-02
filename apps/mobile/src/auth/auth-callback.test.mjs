import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";

import {
  base64ToBase64Url,
  codeVerifierFromBytes,
  consumeAuthCallback,
  exchangeAuthCode,
  pendingAuthStorageKey,
} from "./auth-callback.ts";
import { buildSignInUrl } from "./sign-in.ts";

const codeVerifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const codeChallenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const code = "Q0Tt5S0e2yR7c6f1m9lJ8w3kD4bVxNzPaHgUoEiYcAs";

test("mobile accepts only the pending login once, including duplicate delivery and expired callbacks", async () => {
  const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
  const values = new Map([
    [
      pendingAuthStorageKey,
      JSON.stringify({ state, codeVerifier, createdAt: 1_000 }),
    ],
  ]);
  const storage = {
    getItem: async (key) => values.get(key) ?? null,
    removeItem: async (key) => {
      values.delete(key);
    },
  };
  const callback = `anarlog://auth/callback?code=${code}&state=${state}`;
  const consume = (url, now = 1_000) =>
    consumeAuthCallback({ url, scheme: "anarlog", storage, now });
  const signIn = new URL(
    buildSignInUrl(
      "https://anarlog.so",
      "google",
      "anarlog",
      state,
      codeChallenge,
    ),
  );
  assert.equal(signIn.searchParams.get("desktop_state"), state);
  assert.equal(await consume(callback.replace(`&state=${state}`, "")), null);
  assert.equal(await consume(callback.replace(state, "forged")), null);
  assert.equal(await consume(callback.replace("anarlog:", "attacker:")), null);
  assert.equal(await consume(callback, 15 * 60 * 1_000 + 1_001), null);
  const results = await Promise.all([consume(callback), consume(callback)]);
  assert.deepEqual(results, [{ code, codeVerifier }, null]);
  assert.equal(await consume(callback), null);
});

test("mobile rejects a callback that carries tokens instead of a code", async () => {
  const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
  let installed = false;
  const storage = {
    getItem: async () =>
      JSON.stringify({ state, codeVerifier, createdAt: 1_000 }),
    removeItem: async () => {},
  };
  assert.equal(
    await consumeAuthCallback({
      url: `anarlog://auth/callback?access_token=access&refresh_token=refresh&state=${state}`,
      scheme: "anarlog",
      storage,
      now: 1_000,
      installSession: async () => {
        installed = true;
        return true;
      },
    }),
    null,
  );
  assert.equal(installed, false);
});

test("queued mobile callbacks survive a stale URL and a failed session installation", async () => {
  const state = "8d58e770-3a95-41ba-bfa1-ec03633a3a55";
  let pending = JSON.stringify({ state, codeVerifier, createdAt: 1_000 });
  let release;
  let started;
  const reading = new Promise((resolve) => {
    started = resolve;
  });
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  let firstRead = true;
  const storage = {
    getItem: async () => {
      if (firstRead) {
        firstRead = false;
        started();
        await gate;
      }
      return pending;
    },
    removeItem: async () => {
      pending = null;
    },
  };
  const callback = `anarlog://auth/callback?code=${code}&state=${state}`;
  let available = false;
  let exchanged = null;
  const consume = (url) =>
    consumeAuthCallback({
      url,
      scheme: "anarlog",
      storage,
      now: 1_000,
      installSession: async (grant) => {
        if (!available) return false;
        exchanged = grant;
        return true;
      },
    });
  const stale = consume(callback.replace(state, "stale"));
  await reading;
  const valid = consume(callback);
  release();
  assert.equal(await stale, null);
  assert.equal(await valid, null);
  assert.notEqual(pending, null);
  available = true;
  assert.deepEqual(await consume(callback), { code, codeVerifier });
  assert.deepEqual(exchanged, { code, codeVerifier });
  assert.equal(await consume(callback), null);
});

test("sign-in sends the verifier's S256 challenge and the exchange posts the verifier over HTTPS", async () => {
  const verifier = codeVerifierFromBytes(new Uint8Array(43).fill(255));
  assert.equal(verifier, "_".repeat(43));
  const challenge = base64ToBase64Url(
    createHash("sha256").update(codeVerifier).digest("base64"),
  );
  assert.equal(challenge, codeChallenge);

  const signIn = new URL(
    buildSignInUrl(
      "https://anarlog.so",
      "google",
      "anarlog",
      "8d58e770-3a95-41ba-bfa1-ec03633a3a55",
      challenge,
    ),
  );
  assert.equal(signIn.searchParams.get("code_challenge"), challenge);

  const requests = [];
  const fetchImpl = async (url, init) => {
    requests.push({ url, init });
    return new Response(
      JSON.stringify({ access_token: "access", refresh_token: "refresh" }),
      { status: 200 },
    );
  };
  assert.deepEqual(
    await exchangeAuthCode({
      appUrl: "https://anarlog.so/",
      grant: { code, codeVerifier },
      fetchImpl,
    }),
    { accessToken: "access", refreshToken: "refresh" },
  );
  assert.equal(requests[0].url, "https://anarlog.so/api/desktop-auth/token");
  assert.equal(requests[0].init.method, "POST");
  assert.deepEqual(JSON.parse(requests[0].init.body), {
    code,
    code_verifier: codeVerifier,
  });

  const rejected = await exchangeAuthCode({
    appUrl: "https://anarlog.so",
    grant: { code, codeVerifier },
    fetchImpl: async () =>
      new Response(JSON.stringify({ error: "invalid_grant" }), { status: 400 }),
  });
  assert.equal(rejected, null);
});
