import assert from "node:assert/strict";
import test from "node:test";

import {
  DeviceEnrollmentError,
  consumeDeviceEnrollment,
  listPendingDevices,
  pollDeviceEnrollment,
  requestDeviceEnrollment,
  reviewPendingDevice,
} from "./device-enrollment.ts";

const requestId = "72e4b975-e6cb-4c00-a8a0-e61c55272377";
const input = {
  apiUrl: "https://api.anarlog.test",
  accessToken: "access-token",
  publicKey: "A".repeat(43),
  commitment: "C".repeat(43),
  pickupToken: "T".repeat(43),
  platform: "ios",
  device: { fingerprint: "device-1234", name: "John's iPhone" },
};
const packageValue = {
  ephemeralPublicKey: "K".repeat(43),
  nonce: "N".repeat(32),
  ciphertext: "X".repeat(64),
};

function enrollmentResponse(overrides = {}) {
  return Response.json({
    requestId,
    expiresAt: "2099-01-01T00:00:00Z",
    status: "pending",
    approverPublicKey: null,
    package: null,
    ...overrides,
  });
}

function requester(attempt, fetcher) {
  return pollDeviceEnrollment({
    ...input,
    nonce: "R".repeat(43),
    attempt,
    deriveCode: (id, approverPublicKey) => `${id}:${approverPublicKey}`,
    fetcher,
  });
}

test("registers the mobile device with a commitment and pickup token", async () => {
  let request;
  const enrollment = await requestDeviceEnrollment({
    ...input,
    fetcher: async (url, init) => {
      request = { url: String(url), init };
      return enrollmentResponse();
    },
  });

  assert.equal(
    request.url,
    "https://api.anarlog.test/sync/e2ee/device-enrollments",
  );
  assert.equal(request.init.headers["X-Device-Fingerprint"], "device-1234");
  assert.equal(request.init.headers["X-Anarlog-Device-Name"], "John's iPhone");
  assert.deepEqual(JSON.parse(request.init.body), {
    publicKey: input.publicKey,
    commitment: input.commitment,
    pickupToken: input.pickupToken,
    platform: "ios",
    replaceFingerprint: null,
  });
  assert.equal(enrollment.status, "pending");
});

test("maps a missing account key to first-device bootstrap", async () => {
  const error = await requestDeviceEnrollment({
    ...input,
    fetcher: async () =>
      new Response(
        JSON.stringify({
          error: { code: "e2ee_enrollment_requires_existing_key" },
        }),
        { status: 409 },
      ),
  }).catch((value) => value);

  assert.ok(error instanceof DeviceEnrollmentError);
  assert.equal(error.code, "first_device");
});

test("consumes an approved enrollment package", async () => {
  let request;
  await consumeDeviceEnrollment({
    apiUrl: input.apiUrl,
    accessToken: input.accessToken,
    requestId,
    publicKey: input.publicKey,
    fingerprint: input.device.fingerprint,
    fetcher: async (url, init) => {
      request = { url: String(url), init };
      return new Response(null, { status: 204 });
    },
  });

  assert.match(request.url, /device-enrollments\/72e4b975.*\/consume$/);
  assert.deepEqual(JSON.parse(request.init.body), {
    publicKey: input.publicKey,
  });
});

test("the new device never reveals its nonce for a second approver key", async () => {
  const attempt = { nonce: "R".repeat(43), approval: null };
  const reveals = [];
  let approverPublicKey = "A".repeat(43);
  const fetcher = async (url, init) => {
    if (String(url).endsWith("/reveal")) {
      reveals.push(JSON.parse(init.body));
      return new Response(null, { status: 204 });
    }
    return enrollmentResponse({ approverPublicKey });
  };

  assert.deepEqual(await requester(attempt, fetcher), {
    status: "pending",
    verification: { code: `${requestId}:${"A".repeat(43)}`, confirmed: false },
  });
  approverPublicKey = "B".repeat(43);
  assert.deepEqual(await requester(attempt, fetcher), {
    status: "interrupted",
  });
  assert.deepEqual(reveals, [
    { pickupToken: input.pickupToken, nonce: "R".repeat(43) },
  ]);
});

test("the new device holds a sealed package until the user confirms the code", async () => {
  const attempt = { nonce: "R".repeat(43), approval: null };
  let sealed = false;
  const fetcher = async (url) =>
    String(url).endsWith("/reveal")
      ? new Response(null, { status: 204 })
      : enrollmentResponse({
          approverPublicKey: "A".repeat(43),
          ...(sealed ? { status: "sealed", package: packageValue } : {}),
        });

  await requester(attempt, fetcher);
  sealed = true;
  assert.equal((await requester(attempt, fetcher)).status, "pending");

  attempt.approval.confirmed = true;
  assert.deepEqual(await requester(attempt, fetcher), {
    status: "sealed",
    requestId,
    approverPublicKey: "A".repeat(43),
    package: packageValue,
  });
});

test("reviewing a listed device never seals before the user approves", async () => {
  const requests = [];
  let approverPublicKey = null;
  const fetcher = async (url, init = {}) => {
    const path = new URL(url).pathname;
    requests.push({ path, headers: init.headers });
    if (path.endsWith("/approval")) {
      approverPublicKey = JSON.parse(init.body).approverPublicKey;
      return new Response(null, { status: 204 });
    }
    return Response.json({
      pendingDevices: [
        {
          requestId,
          deviceFingerprint: "desktop-1",
          deviceName: "John's MacBook Pro",
          platform: "macos",
          publicKey: input.publicKey,
          commitment: input.commitment,
          approverPublicKey,
          revealedNonce: approverPublicKey ? "R".repeat(43) : null,
          createdAt: "2026-12-04T03:00:00Z",
          expiresAt: "2099-01-01T00:00:00Z",
          status: "pending",
        },
      ],
    });
  };

  const [device] = await listPendingDevices({ ...input, fetcher });
  const code = await reviewPendingDevice({
    ...input,
    device,
    approverPublicKey: "P".repeat(43),
    deriveCode: (revealedNonce) => `code:${revealedNonce}`,
    signal: new AbortController().signal,
    intervalMs: 0,
    fetcher,
  });

  assert.equal(code, `code:${"R".repeat(43)}`);
  assert.equal(requests[0].headers["X-Anarlog-Device-Approval"], "explicit-v1");
  assert.deepEqual(
    requests.map(({ path }) => path.split("/").at(-1)),
    ["devices", "approval", "devices"],
  );
});

test("reviewing keeps waiting for the code through a failed listing", async () => {
  let listings = 0;
  const fetcher = async (url) => {
    if (new URL(url).pathname.endsWith("/approval")) {
      return new Response(null, { status: 204 });
    }
    listings += 1;
    if (listings === 1) return new Response(null, { status: 503 });
    if (listings === 2) throw new TypeError("Network request failed");
    return Response.json({
      pendingDevices: [
        {
          requestId,
          deviceFingerprint: "desktop-1",
          deviceName: "John's MacBook Pro",
          platform: "macos",
          publicKey: input.publicKey,
          commitment: input.commitment,
          approverPublicKey: "P".repeat(43),
          revealedNonce: "R".repeat(43),
          createdAt: "2026-12-04T03:00:00Z",
          status: "pending",
        },
      ],
    });
  };

  const code = await reviewPendingDevice({
    ...input,
    device: {
      requestId,
      deviceFingerprint: "desktop-1",
      deviceName: "John's MacBook Pro",
      platform: "macos",
      publicKey: input.publicKey,
      commitment: input.commitment,
      approverPublicKey: null,
      revealedNonce: null,
      createdAt: "2026-12-04T03:00:00Z",
    },
    approverPublicKey: "P".repeat(43),
    deriveCode: (revealedNonce) => `code:${revealedNonce}`,
    signal: new AbortController().signal,
    intervalMs: 0,
    fetcher,
  });

  assert.equal(code, `code:${"R".repeat(43)}`);
});
