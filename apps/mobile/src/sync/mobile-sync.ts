import * as Crypto from "expo-crypto";
import * as Device from "expo-device";
import * as SecureStore from "expo-secure-store";

import {
  bootstrapE2eeReplica,
  generateE2eeDeviceEnrollmentKey,
  generateE2eeRecoveryKey,
  getSyncStatus,
  inspectE2eeDeviceEnrollmentKey,
  inspectE2eeRecoveryKey,
  openE2eeDeviceEnrollment,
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
  requestDeviceEnrollment,
  shareDeviceEnrollments,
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
  enrollDevice: async (session, device) => {
    const storageKey = enrollmentKeyStorageKey(session.accountUserId);
    let keyCode = await readSecret(storageKey);
    if (!keyCode) {
      keyCode = generateE2eeDeviceEnrollmentKey();
      await saveSecret(storageKey, keyCode);
    }
    const publicKey = inspectE2eeDeviceEnrollmentKey(keyCode);
    let enrollment: Awaited<ReturnType<typeof requestDeviceEnrollment>>;
    try {
      enrollment = await requestDeviceEnrollment({
        apiUrl: session.apiUrl,
        accessToken: session.accessToken,
        publicKey,
        device,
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
    if (enrollment.status !== "sealed" || !enrollment.package) {
      return { status: "pending" };
    }
    const recoveryKey = openE2eeDeviceEnrollment({
      accountUserId: session.accountUserId,
      requestId: enrollment.requestId,
      keyCode,
      packageValue: enrollment.package,
    });
    return {
      status: "recovered",
      recoveryKey,
      completeEnrollment: async (activeSession = session) => {
        if (!device.fingerprint) return;
        await consumeDeviceEnrollment({
          apiUrl: activeSession.apiUrl,
          accessToken: activeSession.accessToken,
          requestId: enrollment.requestId,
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
  shareEnrollments: async (session, signal) => {
    const recoveryKey = await readSecret(
      recoveryKeyStorageKey(session.accountUserId),
    );
    if (!recoveryKey || signal.aborted) return;
    await shareDeviceEnrollments({
      apiUrl: session.apiUrl,
      accessToken: session.accessToken,
      signal,
      seal: async (requestId, publicKey) =>
        sealE2eeDeviceEnrollment(
          session.accountUserId,
          requestId,
          recoveryKey,
          publicKey,
        ),
    });
  },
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

export function retryMobileSync(): void {
  controller.retry();
}

export async function syncMobileNow(): Promise<void> {
  await controller.syncNow();
}
