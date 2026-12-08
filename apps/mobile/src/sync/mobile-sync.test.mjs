import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";

const sourceRoot = new URL("../", import.meta.url);
const legacyService = "so.anarlog.mobile.cloudsync";
const deviceService = "so.anarlog.mobile.cloudsync.device";
const requestId = "8f4b1c2e-3d5a-4b6c-9d7e-0f1a2b3c4d5e";

const fixture = (globalThis.mobileSyncFixture = {
  keychain: new Map(),
  requests: [],
  openedWith: null,
  bootstrappedWith: null,
  consumeStatus: 204,
  errors: [],
});

const modules = {
  "expo-secure-store": `const fixture = globalThis.mobileSyncFixture;
    export const WHEN_UNLOCKED = 'when-unlocked';
    export const AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY = 'after-first-unlock-this-device-only';
    const id = (key, options) => options.keychainService + '/' + key;
    export async function getItemAsync(key, options) { return fixture.keychain.get(id(key, options))?.value ?? null; }
    export async function setItemAsync(key, value, options) {
      const existing = fixture.keychain.get(id(key, options));
      fixture.keychain.set(id(key, options), { value, accessible: existing?.accessible ?? options.keychainAccessible ?? WHEN_UNLOCKED });
    }
    export async function deleteItemAsync(key, options) { fixture.keychain.delete(id(key, options)); }`,
  "expo-crypto": `export { randomUUID } from 'node:crypto';`,
  "expo-device": `export const deviceName = 'Test iPhone'; export const modelName = 'iPhone';`,
  "react-native": `export const Platform = { OS: 'ios' };`,
  "@/lib/env": `export const env = { apiUrl: 'https://api.anarlog.test' };`,
  "@/lib/error-reporting": `export function captureOperationalError(error, context) { globalThis.mobileSyncFixture.errors.push({ error, context }); }`,
  "@/db/client": `const fixture = globalThis.mobileSyncFixture;
    export function generateE2eeDeviceEnrollmentKey() { return 'generated-enrollment-key'; }
    export function generateE2eeDeviceEnrollmentNonce() { return 'requester-nonce'; }
    export function prepareE2eeDeviceEnrollment() { return { commitment: 'M'.repeat(43), pickupToken: 'pickup-token' }; }
    export function deriveE2eeDeviceEnrollmentCode() { return '123456'; }
    export function generateE2eeDeviceEnrollmentApprover() { throw new Error('unexpected approver'); }
    export function inspectE2eeDeviceEnrollmentKey(keyCode) { return 'public-' + keyCode; }
    export function openE2eeDeviceEnrollment({ keyCode }) { fixture.openedWith = keyCode; return 'enrolled-recovery-key'; }
    export async function generateE2eeRecoveryKey() { return 'generated-recovery-key'; }
    export async function inspectE2eeRecoveryKey() { return { keyId: 'ABCDEFGHIJKLMNOPQRSTUV', memberPublicKey: 'A'.repeat(43) }; }
    export async function bootstrapE2eeReplica({ recoveryKeyCode, device }) { fixture.bootstrappedWith = { recoveryKeyCode, device }; return 'configured'; }
    export async function getSyncStatus() { return { configured: true, running: true, has_unsent_changes: false, last_sync_at_ms: 1, last_error: null, consecutive_failures: 0 }; }
    export async function sealE2eeDeviceEnrollment() { throw new Error('unexpected seal'); }
    export async function stopSync() {}
    export async function syncNow() {}`,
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

globalThis.fetch = async (input, init = {}) => {
  const url = new URL(input);
  const method = init.method ?? "GET";
  fixture.requests.push({ method, path: url.pathname, init });
  if (method === "POST" && url.pathname === "/sync/e2ee/device-enrollments")
    return Response.json({
      requestId,
      status: "sealed",
      approverPublicKey: "A".repeat(43),
      package: {
        ephemeralPublicKey: "E".repeat(43),
        nonce: "N".repeat(32),
        ciphertext: "C".repeat(64),
      },
    });
  if (url.pathname.endsWith("/reveal"))
    return new Response(null, { status: 204 });
  if (url.pathname.endsWith("/consume"))
    return new Response(null, { status: fixture.consumeStatus });
  if (url.pathname === "/sync/e2ee/identity")
    return Response.json({ keyId: "ABCDEFGHIJKLMNOPQRSTUV" });
  if (url.pathname === "/sync/devices")
    return Response.json({ devices: [], pendingDevices: [] });
  return new Response(null, { status: 404 });
};

const {
  activateMobileSync,
  confirmMobileSyncEnrollmentCode,
  getMobileSyncSnapshot,
  removeMobileSyncDeviceKeys,
} = await import("./mobile-sync.ts");

let deactivate = () => {};

afterEach(() => {
  deactivate();
  fixture.keychain.clear();
  fixture.requests = [];
  fixture.openedWith = null;
  fixture.bootstrappedWith = null;
  fixture.consumeStatus = 204;
  fixture.errors = [];
});

function seedLegacy(key, value) {
  fixture.keychain.set(`${legacyService}/${key}`, {
    value,
    accessible: "when-unlocked",
  });
}

function deviceOnly(value) {
  return { value, accessible: "after-first-unlock-this-device-only" };
}

async function waitFor(predicate) {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.fail("condition was not reached");
}

async function confirmCode() {
  await waitFor(() => {
    const { phase, verification } = getMobileSyncSnapshot();
    return phase === "approval_pending" && verification?.code === "123456";
  });
  confirmMobileSyncEnrollmentCode("123456");
}

test("moves an enrolled device's secrets to the device-only keychain class", async () => {
  seedLegacy("anarlog.sync.recovery.user-1", "saved-recovery-key");
  seedLegacy("anarlog.sync.device-fingerprint", "device-fingerprint-1");

  deactivate = activateMobileSync({
    accessToken: "access-token",
    accountUserId: "user-1",
  });
  await waitFor(() => fixture.bootstrappedWith !== null);

  assert.deepEqual(fixture.bootstrappedWith, {
    recoveryKeyCode: "saved-recovery-key",
    device: { fingerprint: "device-fingerprint-1", name: "Test iPhone" },
  });
  assert.deepEqual(Object.fromEntries(fixture.keychain), {
    [`${deviceService}/anarlog.sync.recovery.user-1`]:
      deviceOnly("saved-recovery-key"),
    [`${deviceService}/anarlog.sync.device-fingerprint`]: deviceOnly(
      "device-fingerprint-1",
    ),
  });
});

test("resumes a pending enrollment with the moved key and deletes the key once consumed", async () => {
  seedLegacy("anarlog.sync.enrollment.user-2", "pending-enrollment-key");
  seedLegacy("anarlog.sync.device-fingerprint", "device-fingerprint-2");

  deactivate = activateMobileSync({
    accessToken: "access-token",
    accountUserId: "user-2",
  });
  await confirmCode();
  await waitFor(() => fixture.bootstrappedWith !== null);

  const register = fixture.requests.find(
    ({ method, path }) =>
      method === "POST" && path === "/sync/e2ee/device-enrollments",
  );
  assert.equal(
    new Headers(register.init.headers).get("x-device-fingerprint"),
    "device-fingerprint-2",
  );
  assert.equal(
    JSON.parse(register.init.body).publicKey,
    "public-pending-enrollment-key",
  );
  assert.equal(fixture.openedWith, "pending-enrollment-key");
  assert.ok(
    fixture.requests.some(({ path }) => path.endsWith(`/${requestId}/consume`)),
  );
  assert.deepEqual(fixture.errors, []);
  assert.deepEqual(Object.fromEntries(fixture.keychain), {
    [`${deviceService}/anarlog.sync.device-fingerprint`]: deviceOnly(
      "device-fingerprint-2",
    ),
    [`${deviceService}/anarlog.sync.recovery.user-2`]: deviceOnly(
      "enrolled-recovery-key",
    ),
  });
});

test("keeps the enrollment key when the server does not confirm consumption", async () => {
  fixture.consumeStatus = 503;

  deactivate = activateMobileSync({
    accessToken: "access-token",
    accountUserId: "user-3",
  });
  await confirmCode();
  await waitFor(() => fixture.bootstrappedWith !== null);

  assert.equal(fixture.openedWith, "generated-enrollment-key");
  assert.equal(
    fixture.errors[0]?.context.operation,
    "mobile_sync_enrollment_consume",
  );
  assert.deepEqual(
    fixture.keychain.get(`${deviceService}/anarlog.sync.enrollment.user-3`),
    deviceOnly("generated-enrollment-key"),
  );
});

test("sign-out removes the account's enrollment key and keeps its recovery key unless asked", async () => {
  const slot = (service, kind, account) =>
    `${service}/anarlog.sync.${kind}.${account}`;
  for (const service of [deviceService, legacyService])
    for (const kind of ["recovery", "enrollment"])
      fixture.keychain.set(slot(service, kind, "user-a"), { value: kind });
  fixture.keychain.set(slot(deviceService, "recovery", "user-b"), {
    value: "recovery",
  });

  await removeMobileSyncDeviceKeys("user-a", { recovery: false });
  assert.deepEqual(
    [...fixture.keychain.keys()].sort(),
    [
      slot(deviceService, "recovery", "user-a"),
      slot(legacyService, "recovery", "user-a"),
      slot(deviceService, "recovery", "user-b"),
    ].sort(),
  );

  await removeMobileSyncDeviceKeys("user-a", { recovery: true });
  assert.deepEqual(
    [...fixture.keychain.keys()],
    [slot(deviceService, "recovery", "user-b")],
  );
});
