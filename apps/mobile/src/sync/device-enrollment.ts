export type DeviceEnrollmentPackage = {
  ephemeralPublicKey: string;
  nonce: string;
  ciphertext: string;
};

export type DeviceEnrollmentPlatform =
  | "macos"
  | "windows"
  | "linux"
  | "ios"
  | "android";

export type DeviceEnrollment = {
  requestId: string;
  status: "pending" | "sealed" | "denied";
  approverPublicKey: string | null;
  package: DeviceEnrollmentPackage | null;
};

export type DeviceEnrollmentAttempt = {
  nonce: string | null;
  approval: {
    requestId: string;
    approverPublicKey: string;
    code: string | null;
    confirmed: boolean;
  } | null;
};

export type DeviceEnrollmentVerification = {
  code: string;
  confirmed: boolean;
};

export type DeviceEnrollmentProgress =
  | { status: "pending"; verification: DeviceEnrollmentVerification | null }
  | { status: "denied" }
  | { status: "interrupted" }
  | {
      status: "sealed";
      requestId: string;
      approverPublicKey: string;
      package: DeviceEnrollmentPackage;
    };

export type PendingDevice = {
  requestId: string;
  deviceFingerprint: string;
  deviceName: string | null;
  platform: DeviceEnrollmentPlatform | null;
  publicKey: string;
  commitment: string;
  approverPublicKey: string | null;
  revealedNonce: string | null;
  createdAt: string;
};

export type DeviceEnrollmentErrorCode =
  | "changed"
  | "device_limit"
  | "first_device"
  | "in_review"
  | "invalid_response"
  | "not_entitled"
  | "reauth_required"
  | "unavailable"
  | "unverified";

export class DeviceEnrollmentError extends Error {
  readonly code: DeviceEnrollmentErrorCode;

  constructor(code: DeviceEnrollmentErrorCode) {
    super(
      {
        changed: "This request changed. Start again on the new device.",
        device_limit: "Your plan’s sync device limit is reached.",
        first_device: "This is the first encrypted device.",
        in_review: "Another device is reviewing this request.",
        invalid_response: "The device service returned an invalid response.",
        not_entitled: "Anarlog Pro is required for cloud sync.",
        reauth_required: "Sign in again to continue syncing.",
        unavailable: "Cloud sync is temporarily unavailable.",
        unverified: "Couldn’t verify this device.",
      }[code],
    );
    this.code = code;
    this.name = "DeviceEnrollmentError";
  }
}

const requestIdPattern =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const base64UrlPattern = /^[A-Za-z0-9_-]+$/;
const keyPattern = /^[A-Za-z0-9_-]{43}$/;
const platforms = ["macos", "windows", "linux", "ios", "android"];

function isPackage(value: unknown): value is DeviceEnrollmentPackage {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.ephemeralPublicKey === "string" &&
    candidate.ephemeralPublicKey.length === 43 &&
    base64UrlPattern.test(candidate.ephemeralPublicKey) &&
    typeof candidate.nonce === "string" &&
    candidate.nonce.length === 32 &&
    base64UrlPattern.test(candidate.nonce) &&
    typeof candidate.ciphertext === "string" &&
    candidate.ciphertext.length >= 64 &&
    candidate.ciphertext.length <= 2048 &&
    base64UrlPattern.test(candidate.ciphertext)
  );
}

function isOptionalKey(value: unknown): value is string | null {
  return (
    value === null || (typeof value === "string" && keyPattern.test(value))
  );
}

function isEnrollment(value: unknown): value is DeviceEnrollment {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  if (
    typeof candidate.requestId !== "string" ||
    !requestIdPattern.test(candidate.requestId) ||
    !["pending", "sealed", "denied"].includes(String(candidate.status)) ||
    !isOptionalKey(candidate.approverPublicKey)
  ) {
    return false;
  }
  return candidate.status === "sealed"
    ? isPackage(candidate.package)
    : candidate.package === null;
}

function isPendingDevice(value: unknown): value is PendingDevice {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    candidate.status === "pending" &&
    typeof candidate.requestId === "string" &&
    requestIdPattern.test(candidate.requestId) &&
    typeof candidate.deviceFingerprint === "string" &&
    (candidate.deviceName === null ||
      typeof candidate.deviceName === "string") &&
    (candidate.platform === null ||
      platforms.includes(String(candidate.platform))) &&
    typeof candidate.publicKey === "string" &&
    keyPattern.test(candidate.publicKey) &&
    typeof candidate.commitment === "string" &&
    keyPattern.test(candidate.commitment) &&
    isOptionalKey(candidate.approverPublicKey) &&
    isOptionalKey(candidate.revealedNonce) &&
    typeof candidate.createdAt === "string" &&
    Number.isFinite(Date.parse(candidate.createdAt))
  );
}

async function responseError(
  response: Response,
): Promise<DeviceEnrollmentError> {
  let code: string | null = null;
  try {
    const body: unknown = await response.json();
    if (body && typeof body === "object") {
      const error = (body as Record<string, unknown>).error;
      if (error && typeof error === "object") {
        const value = (error as Record<string, unknown>).code;
        code = typeof value === "string" ? value : null;
      }
    }
  } catch {
    code = null;
  }

  if (response.status === 401) {
    return new DeviceEnrollmentError("reauth_required");
  }
  if (response.status === 403) {
    return new DeviceEnrollmentError(
      code === "sync_device_limit_reached" ? "device_limit" : "not_entitled",
    );
  }
  if (
    response.status === 409 &&
    code === "e2ee_enrollment_requires_existing_key"
  ) {
    return new DeviceEnrollmentError("first_device");
  }
  return new DeviceEnrollmentError("unavailable");
}

async function post(
  fetcher: typeof fetch,
  url: URL,
  headers: Record<string, string>,
  body: unknown,
  signal?: AbortSignal,
): Promise<Response> {
  try {
    return await fetcher(url, {
      method: "POST",
      headers: { ...headers, "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal,
    });
  } catch (error) {
    if (signal?.aborted) throw error;
    throw new DeviceEnrollmentError("unavailable");
  }
}

function enrollmentUrl(apiUrl: string, requestId: string, action: string) {
  return new URL(
    `/sync/e2ee/device-enrollments/${encodeURIComponent(requestId)}/${action}`,
    apiUrl,
  );
}

export function formatDeviceEnrollmentCode(code: string): string {
  return code.replace(/^(\d{3})(\d{3})$/, "$1 $2");
}

export async function requestDeviceEnrollment({
  apiUrl,
  accessToken,
  publicKey,
  commitment,
  pickupToken,
  platform,
  device,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  publicKey: string;
  commitment: string;
  pickupToken: string;
  platform: DeviceEnrollmentPlatform;
  device: { fingerprint?: string | null; name?: string | null };
  fetcher?: typeof fetch;
}): Promise<DeviceEnrollment> {
  if (!device.fingerprint) {
    throw new DeviceEnrollmentError("invalid_response");
  }
  const response = await post(
    fetcher,
    new URL("/sync/e2ee/device-enrollments", apiUrl),
    {
      Authorization: `Bearer ${accessToken}`,
      "X-Device-Fingerprint": device.fingerprint,
      ...(device.name ? { "X-Anarlog-Device-Name": device.name } : {}),
    },
    {
      publicKey,
      commitment,
      pickupToken,
      platform,
      replaceFingerprint: null,
    },
  );
  if (!response.ok) throw await responseError(response);

  let body: unknown;
  try {
    body = await response.json();
  } catch {
    throw new DeviceEnrollmentError("invalid_response");
  }
  if (!isEnrollment(body)) {
    throw new DeviceEnrollmentError("invalid_response");
  }
  return body;
}

// The requester reveals its nonce for at most one approver key, and opens a
// package only from that key after the user confirmed the code. Any later
// change ends the attempt, so a code is never shown for a second approval.
export async function pollDeviceEnrollment({
  apiUrl,
  accessToken,
  publicKey,
  commitment,
  pickupToken,
  nonce,
  platform,
  device,
  attempt,
  deriveCode,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  publicKey: string;
  commitment: string;
  pickupToken: string;
  nonce: string;
  platform: DeviceEnrollmentPlatform;
  device: { fingerprint?: string | null; name?: string | null };
  attempt: DeviceEnrollmentAttempt;
  deriveCode: (requestId: string, approverPublicKey: string) => string;
  fetcher?: typeof fetch;
}): Promise<DeviceEnrollmentProgress> {
  const enrollment = await requestDeviceEnrollment({
    apiUrl,
    accessToken,
    publicKey,
    commitment,
    pickupToken,
    platform,
    device,
    fetcher,
  });
  if (enrollment.status === "denied") return { status: "denied" };

  if (!attempt.approval) {
    if (!enrollment.approverPublicKey) {
      return { status: "pending", verification: null };
    }
    attempt.approval = {
      requestId: enrollment.requestId,
      approverPublicKey: enrollment.approverPublicKey,
      code: null,
      confirmed: false,
    };
  } else if (
    attempt.approval.requestId !== enrollment.requestId ||
    attempt.approval.approverPublicKey !== enrollment.approverPublicKey
  ) {
    return { status: "interrupted" };
  }

  const approval = attempt.approval;
  if (approval.code === null) {
    const response = await post(
      fetcher,
      enrollmentUrl(apiUrl, approval.requestId, "reveal"),
      {
        Authorization: `Bearer ${accessToken}`,
        ...(device.fingerprint
          ? { "X-Device-Fingerprint": device.fingerprint }
          : {}),
      },
      { pickupToken, nonce },
    );
    if (response.status === 409) return { status: "interrupted" };
    if (!response.ok) throw await responseError(response);
    approval.code = deriveCode(approval.requestId, approval.approverPublicKey);
  }
  if (approval.confirmed && enrollment.package) {
    return {
      status: "sealed",
      requestId: approval.requestId,
      approverPublicKey: approval.approverPublicKey,
      package: enrollment.package,
    };
  }
  return {
    status: "pending",
    verification: { code: approval.code, confirmed: approval.confirmed },
  };
}

export async function consumeDeviceEnrollment({
  apiUrl,
  accessToken,
  requestId,
  publicKey,
  fingerprint,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  requestId: string;
  publicKey: string;
  fingerprint: string;
  fetcher?: typeof fetch;
}): Promise<void> {
  const response = await post(
    fetcher,
    enrollmentUrl(apiUrl, requestId, "consume"),
    {
      Authorization: `Bearer ${accessToken}`,
      "X-Device-Fingerprint": fingerprint,
    },
    { publicKey },
  );
  if (!response.ok) throw await responseError(response);
}

export async function listPendingDevices({
  apiUrl,
  accessToken,
  signal,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  signal?: AbortSignal;
  fetcher?: typeof fetch;
}): Promise<PendingDevice[]> {
  let response: Response;
  try {
    response = await fetcher(new URL("/sync/devices", apiUrl), {
      headers: {
        Authorization: `Bearer ${accessToken}`,
        "X-Anarlog-Device-Approval": "explicit-v1",
      },
      signal,
    });
  } catch (error) {
    if (signal?.aborted) throw error;
    throw new DeviceEnrollmentError("unavailable");
  }
  if (!response.ok) throw await responseError(response);
  let body: unknown;
  try {
    body = await response.json();
  } catch {
    throw new DeviceEnrollmentError("invalid_response");
  }
  const pendingDevices =
    body && typeof body === "object"
      ? (body as Record<string, unknown>).pendingDevices
      : undefined;
  if (!Array.isArray(pendingDevices)) {
    throw new DeviceEnrollmentError("invalid_response");
  }
  return pendingDevices.filter(isPendingDevice);
}

// Starts this device's review and waits for the new device to reveal its
// nonce. Resolves with the verification code; sealing needs a separate approve.
export async function reviewPendingDevice({
  apiUrl,
  accessToken,
  device,
  approverPublicKey,
  deriveCode,
  signal,
  intervalMs = 2_000,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  device: PendingDevice;
  approverPublicKey: string;
  deriveCode: (revealedNonce: string) => string;
  signal: AbortSignal;
  intervalMs?: number;
  fetcher?: typeof fetch;
}): Promise<string> {
  const response = await post(
    fetcher,
    enrollmentUrl(apiUrl, device.requestId, "approval"),
    { Authorization: `Bearer ${accessToken}` },
    { approverPublicKey },
    signal,
  );
  if (response.status === 409) throw new DeviceEnrollmentError("in_review");
  if (response.status === 404) throw new DeviceEnrollmentError("changed");
  if (!response.ok) throw await responseError(response);

  for (;;) {
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(resolve, intervalMs);
      signal.addEventListener(
        "abort",
        () => {
          clearTimeout(timer);
          reject(signal.reason);
        },
        { once: true },
      );
    });
    let pendingDevices: PendingDevice[];
    try {
      pendingDevices = await listPendingDevices({
        apiUrl,
        accessToken,
        signal,
        fetcher,
      });
    } catch (error) {
      if (
        error instanceof DeviceEnrollmentError &&
        error.code === "unavailable"
      ) {
        continue;
      }
      throw error;
    }
    const current = pendingDevices.find(
      ({ requestId }) => requestId === device.requestId,
    );
    if (
      !current ||
      current.publicKey !== device.publicKey ||
      current.commitment !== device.commitment ||
      current.approverPublicKey !== approverPublicKey
    ) {
      throw new DeviceEnrollmentError("changed");
    }
    if (current.revealedNonce) {
      try {
        return deriveCode(current.revealedNonce);
      } catch {
        throw new DeviceEnrollmentError("unverified");
      }
    }
  }
}

export async function sealPendingDevice({
  apiUrl,
  accessToken,
  requestId,
  packageValue,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  requestId: string;
  packageValue: DeviceEnrollmentPackage;
  fetcher?: typeof fetch;
}): Promise<void> {
  const response = await post(
    fetcher,
    enrollmentUrl(apiUrl, requestId, "seal"),
    { Authorization: `Bearer ${accessToken}` },
    packageValue,
  );
  if (response.status === 404 || response.status === 409) {
    throw new DeviceEnrollmentError("changed");
  }
  if (!response.ok) throw await responseError(response);
}

export async function denyPendingDevice({
  apiUrl,
  accessToken,
  requestId,
  fetcher = fetch,
}: {
  apiUrl: string;
  accessToken: string;
  requestId: string;
  fetcher?: typeof fetch;
}): Promise<void> {
  const response = await post(
    fetcher,
    enrollmentUrl(apiUrl, requestId, "deny"),
    { Authorization: `Bearer ${accessToken}` },
    undefined,
  );
  if (!response.ok && response.status !== 404) {
    throw await responseError(response);
  }
}
