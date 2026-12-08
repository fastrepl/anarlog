import * as Crypto from "expo-crypto";
import * as Device from "expo-device";
import * as SecureStore from "expo-secure-store";
import { Platform } from "react-native";

import {
  bootstrapE2eeReplica,
  deriveE2eeDeviceEnrollmentCode,
  generateE2eeDeviceEnrollmentApprover,
  generateE2eeDeviceEnrollmentKey,
  generateE2eeDeviceEnrollmentNonce,
  generateE2eeRecoveryKey,
  getSyncStatus,
  inspectE2eeDeviceEnrollmentKey,
  inspectE2eeRecoveryKey,
  openE2eeDeviceEnrollment,
  prepareE2eeDeviceEnrollment,
  stopSync,
  sealE2eeDeviceEnrollment,
  syncNow,
} from "@/db/client";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";
import { MobileSyncController } from "@/sync/controller";
import {
  DeviceEnrollmentError,
  consumeDeviceEnrollment,
  denyPendingDevice,
  listPendingDevices,
  pollDeviceEnrollment,
  reviewPendingDevice,
  sealPendingDevice,
  type DeviceEnrollmentProgress,
  type PendingDevice,
} from "@/sync/device-enrollment";
import { claimReplicaIdentity } from "@/sync/identity";

const keychainOptions: SecureStore.SecureStoreOptions = {
  keychainService: "so.anarlog.mobile.cloudsync.device",
  keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY,
};
const legacyKeychainOptions: SecureStore.SecureStoreOptions = {
  keychainService: "so.anarlog.mobile.cloudsync",
};
const deviceFingerprintKey = "anarlog.sync.device-fingerprint";
const accountIdPattern = /^[A-Za-z0-9_-]{1,128}$/;
const fingerprintPattern = /^[A-Za-z0-9_-]{8,128}$/;

function recoveryKeyStorageKey(accountUserId: string): string {
  if (!accountIdPattern.test(accountUserId)) {
    throw new Error("Unexpected account identity.");
  }
  return `anarlog.sync.recovery.${accountUserId}`;
}

function enrollmentKeyStorageKey(accountUserId: string): string {
  if (!accountIdPattern.test(accountUserId)) {
    throw new Error("Unexpected account identity.");
  }
  return `anarlog.sync.enrollment.${accountUserId}`;
}

async function readSecret(key: string): Promise<string | null> {
  const value = await SecureStore.getItemAsync(key, keychainOptions);
  if (value !== null) return value;
  const legacyValue = await SecureStore.getItemAsync(
    key,
    legacyKeychainOptions,
  );
  if (legacyValue !== null) await saveSecret(key, legacyValue);
  return legacyValue;
}

async function saveSecret(key: string, value: string): Promise<void> {
  await SecureStore.setItemAsync(key, value, keychainOptions);
  await SecureStore.deleteItemAsync(key, legacyKeychainOptions);
}

async function deleteSecret(key: string): Promise<void> {
  await SecureStore.deleteItemAsync(key, keychainOptions);
  await SecureStore.deleteItemAsync(key, legacyKeychainOptions);
}

async function getDeviceFingerprint(): Promise<string> {
  const stored = await readSecret(deviceFingerprintKey);
  if (stored && fingerprintPattern.test(stored)) {
    return stored;
  }

  const fingerprint = Crypto.randomUUID();
  await saveSecret(deviceFingerprintKey, fingerprint);
  return fingerprint;
}

const controller = new MobileSyncController({
  readRecoveryKey: async (accountUserId) =>
    await readSecret(recoveryKeyStorageKey(accountUserId)),
  saveRecoveryKey: async (accountUserId, recoveryKey) => {
    await saveSecret(recoveryKeyStorageKey(accountUserId), recoveryKey);
  },
  deleteRecoveryKey: async (accountUserId) => {
    await deleteSecret(recoveryKeyStorageKey(accountUserId));
  },
  generateRecoveryKey: generateE2eeRecoveryKey,
  inspectRecoveryKey: inspectE2eeRecoveryKey,
  claimIdentity: async (session, keyId) => {
    await claimReplicaIdentity({
      apiUrl: session.apiUrl,
      accessToken: session.accessToken,
      keyId,
    });
  },
  getDevice: async () => ({
    fingerprint: await getDeviceFingerprint(),
    name: Device.deviceName ?? Device.modelName,
  }),
  enrollDevice: async (session, device, attempt) => {
    const storageKey = enrollmentKeyStorageKey(session.accountUserId);
    let keyCode = await readSecret(storageKey);
    if (!keyCode) {
      keyCode = generateE2eeDeviceEnrollmentKey();
      await saveSecret(storageKey, keyCode);
    }
    const publicKey = inspectE2eeDeviceEnrollmentKey(keyCode);
    const nonce = (attempt.nonce ??= generateE2eeDeviceEnrollmentNonce());
    const { commitment, pickupToken } = prepareE2eeDeviceEnrollment(
      keyCode,
      nonce,
    );
    let progress: DeviceEnrollmentProgress;
    try {
      progress = await pollDeviceEnrollment({
        apiUrl: session.apiUrl,
        accessToken: session.accessToken,
        publicKey,
        commitment,
        pickupToken,
        nonce,
        platform: Platform.OS === "ios" ? "ios" : "android",
        device,
        attempt,
        deriveCode: (requestId, approverPublicKey) =>
          deriveE2eeDeviceEnrollmentCode({
            accountUserId: session.accountUserId,
            requestId,
            publicKey,
            commitment,
            approverPublicKey,
            requesterNonce: nonce,
          }),
      });
    } catch (error) {
      if (
        error instanceof DeviceEnrollmentError &&
        error.code === "first_device"
      ) {
        return { status: "first_device" };
      }
      throw error;
    }
    if (progress.status === "denied") {
      await deleteSecret(storageKey);
      return progress;
    }
    if (progress.status !== "sealed") return progress;
    const recoveryKey = openE2eeDeviceEnrollment({
      accountUserId: session.accountUserId,
      requestId: progress.requestId,
      keyCode,
      approverPublicKey: progress.approverPublicKey,
      packageValue: progress.package,
    });
    return {
      status: "recovered",
      recoveryKey,
      completeEnrollment: async (activeSession = session) => {
        if (!device.fingerprint) return;
        await consumeDeviceEnrollment({
          apiUrl: activeSession.apiUrl,
          accessToken: activeSession.accessToken,
          requestId: progress.requestId,
          publicKey,
          fingerprint: device.fingerprint,
        })
          .then(() => deleteSecret(storageKey))
          .catch((error) => {
            captureOperationalError(error, {
              operation: "mobile_sync_enrollment_consume",
              level: "warning",
            });
          });
      },
    };
  },
  bootstrap: async (session, recoveryKeyCode, device) =>
    await bootstrapE2eeReplica({
      apiUrl: session.apiUrl,
      accessToken: session.accessToken,
      accountUserId: session.accountUserId,
      recoveryKeyCode,
      device,
    }),
  stop: stopSync,
  syncNow,
  getStatus: getSyncStatus,
  reportError: (error, operation) => {
    captureOperationalError(error, { operation, level: "warning" });
  },
});

export const subscribeMobileSync = controller.subscribe;
export const getMobileSyncSnapshot = controller.getSnapshot;
export const getMobileSyncActivity = controller.getActivity;

export function activateMobileSync({
  accessToken,
  accountUserId,
}: {
  accessToken: string;
  accountUserId: string;
}): () => void {
  return controller.activate({
    apiUrl: env.apiUrl,
    accessToken,
    accountUserId,
  });
}

export function refreshMobileSyncSession({
  accessToken,
  accountUserId,
}: {
  accessToken: string;
  accountUserId: string;
}): void {
  controller.updateAccessToken({
    apiUrl: env.apiUrl,
    accessToken,
    accountUserId,
  });
}

export function suspendMobileSync(): void {
  controller.suspend();
}

// Matches desktop sign-out: the enrollment key always goes, the recovery key
// only when asked, since this device may hold its only copy.
export async function removeMobileSyncDeviceKeys(
  accountUserId: string,
  { recovery }: { recovery: boolean },
): Promise<void> {
  await deleteSecret(enrollmentKeyStorageKey(accountUserId));
  if (recovery) await deleteSecret(recoveryKeyStorageKey(accountUserId));
}

export function retryMobileSync(): void {
  controller.retry();
}

export async function syncMobileNow(): Promise<void> {
  await controller.syncNow();
}

export function confirmMobileSyncEnrollmentCode(code: string): void {
  controller.confirmEnrollmentCode(code);
}

export function cancelMobileSyncEnrollment(): void {
  controller.cancelEnrollment();
}

export async function enterMobileSyncRecoveryKey(
  recoveryKey: string,
): Promise<void> {
  await controller.enterRecoveryKey(recoveryKey);
}

export async function listMobileSyncPendingDevices(
  accessToken: string,
  signal: AbortSignal,
): Promise<PendingDevice[]> {
  const [devices, fingerprint] = await Promise.all([
    listPendingDevices({ apiUrl: env.apiUrl, accessToken, signal }),
    getDeviceFingerprint(),
  ]);
  return devices.filter((device) => device.deviceFingerprint !== fingerprint);
}

export async function reviewMobileSyncDevice({
  accessToken,
  accountUserId,
  device,
  signal,
}: {
  accessToken: string;
  accountUserId: string;
  device: PendingDevice;
  signal: AbortSignal;
}): Promise<{ code: string; approverKey: string }> {
  const { approverKey, approverPublicKey } =
    generateE2eeDeviceEnrollmentApprover();
  const code = await reviewPendingDevice({
    apiUrl: env.apiUrl,
    accessToken,
    device,
    approverPublicKey,
    signal,
    deriveCode: (revealedNonce) =>
      deriveE2eeDeviceEnrollmentCode({
        accountUserId,
        requestId: device.requestId,
        publicKey: device.publicKey,
        commitment: device.commitment,
        approverPublicKey,
        requesterNonce: revealedNonce,
      }),
  });
  return { code, approverKey };
}

export async function approveMobileSyncDevice({
  accessToken,
  accountUserId,
  device,
  approverKey,
}: {
  accessToken: string;
  accountUserId: string;
  device: PendingDevice;
  approverKey: string;
}): Promise<void> {
  const recoveryKey = await readSecret(recoveryKeyStorageKey(accountUserId));
  if (!recoveryKey) {
    throw new Error(
      "This device needs to finish syncing before it can approve others.",
    );
  }
  await sealPendingDevice({
    apiUrl: env.apiUrl,
    accessToken,
    requestId: device.requestId,
    packageValue: sealE2eeDeviceEnrollment({
      accountUserId,
      requestId: device.requestId,
      approverKey,
      recoveryKey,
      publicKey: device.publicKey,
    }),
  });
}

export async function denyMobileSyncDevice({
  accessToken,
  requestId,
}: {
  accessToken: string;
  requestId: string;
}): Promise<void> {
  await denyPendingDevice({ apiUrl: env.apiUrl, accessToken, requestId });
}
