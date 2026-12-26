import { Directory, File, Paths } from "expo-file-system";

import type {
  LiveQueryClient,
  Row,
  TransactionClient,
  TransactionStatement,
  Unsubscribe,
} from "@anlg/db-runtime";
import {
  MobileDbBridge,
  type MobileDbBridgeLike,
  type QueryEventListener,
} from "@anlg/mobile-bridge";

import { applyPendingLocalDatabaseReset } from "@/db/reset";
import { captureOperationalError } from "@/lib/error-reporting";
import {
  isExpectedReplicaCredentialError,
  requestReplicaCredentials,
  type E2eeRecoveryKeyIdentity,
} from "@/sync/replica-credentials";

export type { E2eeRecoveryKeyIdentity } from "@/sync/replica-credentials";

let bridge: MobileDbBridgeLike | null = null;

function filePath(uri: string): string {
  return decodeURIComponent(uri.replace(/^file:\/\//, ""));
}

function getBridge(): MobileDbBridgeLike {
  if (!bridge) {
    try {
      const backup = applyPendingLocalDatabaseReset();
      if (backup)
        console.warn(`[db] started fresh; previous database kept as ${backup}`);
    } catch (error) {
      captureOperationalError(error, {
        operation: "database_reset",
        level: "warning",
      });
    }
    const databaseDirectory = new Directory(Paths.document, "SQLite");
    databaseDirectory.create({ intermediates: true, idempotent: true });
    const databaseUri = new File(databaseDirectory, "anarlog.db").uri;
    const databasePath = filePath(databaseUri);
    bridge = MobileDbBridge.open(databasePath, "disabled");
    bridge.configureAttachmentStorage(
      filePath(Paths.document.uri),
      filePath(Paths.cache.uri),
    );
  }
  return bridge;
}

export async function restoreAttachment(
  input: {
    sessionId: string;
    attachmentId: string;
    objectId: string;
    objectKey: string;
    signedUrl: string;
    supabaseUrl: string;
    ciphertextSha256: string;
    ciphertextSizeBytes: number;
    formatVersion: number;
  },
  signal?: AbortSignal,
): Promise<{
  attachmentId: string;
  sessionId: string;
  relativePath: string;
  sizeBytes: number;
  sha256: string;
}> {
  try {
    return JSON.parse(
      await getBridge().restoreAttachment(
        JSON.stringify(input),
        signal ? { signal } : undefined,
      ),
    ) as {
      attachmentId: string;
      sessionId: string;
      relativePath: string;
      sizeBytes: number;
      sha256: string;
    };
  } catch (error) {
    captureOperationalError(error, { operation: "attachment_restore" });
    throw error;
  }
}

export type AttachmentUploadDescriptor = {
  attachmentRef: string;
  versionRef: string;
  ciphertextSizeBytes: number;
  formatVersion: number;
};

export type PreparedAttachmentUpload = {
  cacheId: string;
  ciphertextSha256: string;
  ciphertextSizeBytes: number;
};

export async function describeAttachmentUpload(
  jobId: string,
  attemptCount: number,
  signal?: AbortSignal,
): Promise<AttachmentUploadDescriptor> {
  try {
    const value: unknown = JSON.parse(
      await getBridge().describeAttachmentUpload(
        jobId,
        attemptCount,
        signal ? { signal } : undefined,
      ),
    );
    if (!value || typeof value !== "object") {
      throw new Error("Unexpected attachment upload descriptor");
    }
    const descriptor = value as Record<string, unknown>;
    if (
      !isBlindAttachmentRef(descriptor.attachmentRef) ||
      !isBlindAttachmentRef(descriptor.versionRef) ||
      !isPositiveSafeInteger(descriptor.ciphertextSizeBytes) ||
      descriptor.formatVersion !== 1
    ) {
      throw new Error("Unexpected attachment upload descriptor");
    }
    return descriptor as AttachmentUploadDescriptor;
  } catch (error) {
    captureOperationalError(error, {
      operation: "attachment_upload_describe",
    });
    throw error;
  }
}

export async function prepareAttachmentUpload(
  input: {
    jobId: string;
    attemptCount: number;
    objectId: string;
    objectKey: string;
  },
  signal?: AbortSignal,
): Promise<PreparedAttachmentUpload> {
  try {
    const value: unknown = JSON.parse(
      await getBridge().prepareAttachmentUpload(
        input.jobId,
        input.attemptCount,
        input.objectId,
        input.objectKey,
        signal ? { signal } : undefined,
      ),
    );
    if (!value || typeof value !== "object") {
      throw new Error("Unexpected prepared attachment upload");
    }
    const prepared = value as Record<string, unknown>;
    if (
      typeof prepared.cacheId !== "string" ||
      !isUuidV4(prepared.cacheId) ||
      typeof prepared.ciphertextSha256 !== "string" ||
      !/^[0-9a-f]{64}$/.test(prepared.ciphertextSha256) ||
      !isPositiveSafeInteger(prepared.ciphertextSizeBytes)
    ) {
      throw new Error("Unexpected prepared attachment upload");
    }
    return prepared as PreparedAttachmentUpload;
  } catch (error) {
    captureOperationalError(error, {
      operation: "attachment_upload_prepare",
    });
    throw error;
  }
}

export async function readAttachmentUploadRange(
  input: {
    jobId: string;
    attemptCount: number;
    cacheId: string;
    start: number;
    end: number;
  },
  signal?: AbortSignal,
): Promise<Uint8Array> {
  try {
    return new Uint8Array(
      await getBridge().readAttachmentUploadRange(
        input.jobId,
        input.attemptCount,
        input.cacheId,
        input.start,
        input.end,
        signal ? { signal } : undefined,
      ),
    );
  } catch (error) {
    captureOperationalError(error, {
      operation: "attachment_upload_read",
    });
    throw error;
  }
}

export async function cleanupAttachmentUploadCache(
  input: { jobId: string; attemptCount: number; cacheId: string },
  signal?: AbortSignal,
): Promise<boolean> {
  try {
    return await getBridge().cleanupAttachmentUploadCache(
      input.jobId,
      input.attemptCount,
      input.cacheId,
      signal ? { signal } : undefined,
    );
  } catch (error) {
    captureOperationalError(error, {
      operation: "attachment_upload_cleanup",
      level: "warning",
    });
    throw error;
  }
}

function isBlindAttachmentRef(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9_-]{43}$/.test(value);
}

function isPositiveSafeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

function isUuidV4(value: string): boolean {
  return /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(
    value,
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function execute<T = Row>(
  sql: string,
  params: unknown[] = [],
): Promise<T[]> {
  try {
    return JSON.parse(getBridge().execute(sql, JSON.stringify(params))) as T[];
  } catch (error) {
    captureOperationalError(error, { operation: "database_execute" });
    throw error;
  }
}

async function executeTransaction(
  statements: TransactionStatement[],
): Promise<number[]> {
  try {
    return JSON.parse(
      getBridge().executeTransaction(JSON.stringify(statements)),
    ) as number[];
  } catch (error) {
    captureOperationalError(error, { operation: "database_transaction" });
    throw error;
  }
}

async function subscribe<T = Row>(
  sql: string,
  params: unknown[],
  options: { onData: (rows: T[]) => void; onError?: (error: string) => void },
): Promise<Unsubscribe> {
  let active = true;
  const listener: QueryEventListener = {
    onResult(rowsJson) {
      if (!active) return;
      try {
        options.onData(JSON.parse(rowsJson) as T[]);
      } catch (error) {
        const message = errorMessage(error);
        captureOperationalError(error, {
          operation: "database_live_query_decode",
        });
        options.onError?.(message);
      }
    },
    onError(message) {
      if (!active) return;
      captureOperationalError(new Error(message), {
        operation: "database_live_query",
      });
      options.onError?.(message);
    },
  };

  let subscriptionId: string;
  try {
    subscriptionId = getBridge().subscribe(
      sql,
      JSON.stringify(params),
      listener,
    );
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_live_query_subscribe",
    });
    throw error;
  }

  return async () => {
    if (!active) return;
    active = false;
    try {
      getBridge().unsubscribe(subscriptionId);
    } catch (error) {
      captureOperationalError(error, {
        operation: "database_live_query_unsubscribe",
        level: "warning",
      });
    }
  };
}

export type MobileSyncStatus = {
  configured: boolean;
  running: boolean;
  has_unsent_changes: boolean | null;
  last_sync_at_ms: number | null;
  last_error: string | null;
  consecutive_failures: number;
};

export async function generateE2eeRecoveryKey(): Promise<string> {
  try {
    return getBridge().generateE2eeRecoveryKey();
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_recovery_key_generate",
    });
    throw error;
  }
}

export async function inspectE2eeRecoveryKey(
  recoveryKeyCode: string,
): Promise<E2eeRecoveryKeyIdentity> {
  try {
    const value: unknown = JSON.parse(
      getBridge().inspectE2eeRecoveryKey(recoveryKeyCode),
    );
    if (!value || typeof value !== "object") {
      throw new Error("Unexpected recovery key identity");
    }
    const candidate = value as Record<string, unknown>;
    if (
      typeof candidate.keyId !== "string" ||
      !/^[A-Za-z0-9_-]{22}$/.test(candidate.keyId) ||
      typeof candidate.memberPublicKey !== "string" ||
      !/^[A-Za-z0-9_-]{43}$/.test(candidate.memberPublicKey)
    ) {
      throw new Error("Unexpected recovery key identity");
    }
    return {
      keyId: candidate.keyId,
      memberPublicKey: candidate.memberPublicKey,
    };
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_recovery_key_inspect",
    });
    throw error;
  }
}

export function generateE2eeDeviceEnrollmentKey(): string {
  try {
    return getBridge().generateE2eeDeviceEnrollmentKey();
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_key_generate",
    });
    throw error;
  }
}

export function inspectE2eeDeviceEnrollmentKey(keyCode: string): string {
  try {
    const publicKey = getBridge().inspectE2eeDeviceEnrollmentKey(keyCode);
    if (!/^[A-Za-z0-9_-]{43}$/.test(publicKey)) {
      throw new Error("Unexpected device enrollment public key");
    }
    return publicKey;
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_key_inspect",
    });
    throw error;
  }
}

export function generateE2eeDeviceEnrollmentApprover(): {
  approverKey: string;
  approverPublicKey: string;
} {
  try {
    const approverKey = getBridge().generateE2eeDeviceEnrollmentApprover();
    const approverPublicKey =
      getBridge().inspectE2eeDeviceEnrollmentApprover(approverKey);
    if (!/^[A-Za-z0-9_-]{43}$/.test(approverPublicKey)) {
      throw new Error("Unexpected device enrollment approver key");
    }
    return { approverKey, approverPublicKey };
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_approver_generate",
    });
    throw error;
  }
}

export function generateE2eeDeviceEnrollmentNonce(): string {
  try {
    return getBridge().generateE2eeDeviceEnrollmentNonce();
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_nonce_generate",
    });
    throw error;
  }
}

export function prepareE2eeDeviceEnrollment(
  keyCode: string,
  nonce: string,
): { commitment: string; pickupToken: string } {
  try {
    const value: unknown = JSON.parse(
      getBridge().prepareE2eeDeviceEnrollment(keyCode, nonce),
    );
    const candidate = (value ?? {}) as Record<string, unknown>;
    if (
      typeof candidate.commitment !== "string" ||
      !/^[A-Za-z0-9_-]{43}$/.test(candidate.commitment) ||
      typeof candidate.pickupToken !== "string" ||
      !/^[A-Za-z0-9_-]{43}$/.test(candidate.pickupToken)
    ) {
      throw new Error("Unexpected device enrollment request");
    }
    return {
      commitment: candidate.commitment,
      pickupToken: candidate.pickupToken,
    };
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_prepare",
    });
    throw error;
  }
}

export function deriveE2eeDeviceEnrollmentCode({
  accountUserId,
  requestId,
  publicKey,
  commitment,
  approverPublicKey,
  requesterNonce,
}: {
  accountUserId: string;
  requestId: string;
  publicKey: string;
  commitment: string;
  approverPublicKey: string;
  requesterNonce: string;
}): string {
  return getBridge().deriveE2eeDeviceEnrollmentCode(
    accountUserId,
    requestId,
    publicKey,
    commitment,
    approverPublicKey,
    requesterNonce,
  );
}

export function sealE2eeDeviceEnrollment({
  accountUserId,
  requestId,
  approverKey,
  recoveryKey,
  publicKey,
}: {
  accountUserId: string;
  requestId: string;
  approverKey: string;
  recoveryKey: string;
  publicKey: string;
}): { ephemeralPublicKey: string; nonce: string; ciphertext: string } {
  return JSON.parse(
    getBridge().sealE2eeDeviceEnrollment(
      accountUserId,
      requestId,
      approverKey,
      recoveryKey,
      publicKey,
    ),
  );
}

export function openE2eeDeviceEnrollment({
  accountUserId,
  requestId,
  keyCode,
  approverPublicKey,
  packageValue,
}: {
  accountUserId: string;
  requestId: string;
  keyCode: string;
  approverPublicKey: string;
  packageValue: {
    ephemeralPublicKey: string;
    nonce: string;
    ciphertext: string;
  };
}): string {
  try {
    return getBridge().openE2eeDeviceEnrollment(
      accountUserId,
      requestId,
      keyCode,
      approverPublicKey,
      JSON.stringify(packageValue),
    );
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_device_enrollment_open",
    });
    throw error;
  }
}

export async function configureE2eeReplica({
  workspaceId,
  witnessEndpoint,
  witnessAccessToken,
  recoveryKeyCode,
}: {
  workspaceId: string;
  witnessEndpoint: string;
  witnessAccessToken: string;
  recoveryKeyCode: string;
}): Promise<"configured" | "account_mismatch"> {
  try {
    const result = getBridge().configureE2eeReplica(
      workspaceId,
      witnessEndpoint,
      witnessAccessToken,
      recoveryKeyCode,
    );
    if (result !== "configured" && result !== "account_mismatch") {
      throw new Error(`Unexpected replica configuration result: ${result}`);
    }
    return result;
  } catch (error) {
    captureOperationalError(error, {
      operation: "database_replica_configure",
    });
    throw error;
  }
}

export async function bootstrapE2eeReplica({
  apiUrl,
  accessToken,
  accountUserId,
  recoveryKeyCode,
  device,
}: {
  apiUrl: string;
  accessToken: string;
  accountUserId: string;
  recoveryKeyCode: string;
  device?: { fingerprint?: string | null; name?: string | null };
}): Promise<"configured" | "account_mismatch"> {
  try {
    const identity = await inspectE2eeRecoveryKey(recoveryKeyCode);
    const credentials = await requestReplicaCredentials({
      apiUrl,
      accessToken,
      accountUserId,
      identity,
      device,
    });
    const result = await configureE2eeReplica({
      workspaceId: credentials.workspaceId,
      witnessEndpoint: new URL(
        `/sync/e2ee/witness/${encodeURIComponent(credentials.workspaceId)}`,
        apiUrl,
      ).toString(),
      witnessAccessToken: accessToken,
      recoveryKeyCode,
    });
    if (result === "configured") {
      await startSync();
    }
    return result;
  } catch (error) {
    if (!isExpectedReplicaCredentialError(error)) {
      captureOperationalError(error, {
        operation: "database_replica_bootstrap",
      });
    }
    throw error;
  }
}

export async function startSync(): Promise<void> {
  try {
    getBridge().startCloudsync();
  } catch (error) {
    captureOperationalError(error, { operation: "database_sync_start" });
    throw error;
  }
}

export async function stopSync(): Promise<void> {
  try {
    getBridge().stopCloudsync();
  } catch (error) {
    captureOperationalError(error, { operation: "database_sync_stop" });
    throw error;
  }
}

export async function syncNow(): Promise<void> {
  try {
    getBridge().cloudsyncSyncNow();
  } catch (error) {
    captureOperationalError(error, { operation: "database_sync_now" });
    throw error;
  }
}

export type NoteHome = {
  workspaceId: string;
  kind: "personal" | "device";
  isDefault: boolean;
};

export function listNoteHomes(): NoteHome[] {
  return JSON.parse(getBridge().listNoteHomes()) as NoteHome[];
}

export function sessionNoteHome(sessionId: string): NoteHome | null {
  return JSON.parse(getBridge().sessionNoteHome(sessionId)) as NoteHome | null;
}

export function setNoteHomeDefault(workspaceId: string): void {
  getBridge().setNoteHomeDefault(workspaceId);
}

export function moveSessionHome(
  sessionId: string,
  workspaceId: string,
): "moved" | "attachment_backups" | "shared" | "not_on_this_device" {
  const result = getBridge().moveSessionHome(sessionId, workspaceId);
  if (
    result !== "moved" &&
    result !== "attachment_backups" &&
    result !== "shared" &&
    result !== "not_on_this_device"
  ) {
    throw new Error(`Unexpected note move result: ${result}`);
  }
  return result;
}

export async function getSyncStatus(): Promise<MobileSyncStatus> {
  return JSON.parse(getBridge().cloudsyncStatus()) as MobileSyncStatus;
}

export const mobileLiveQueryClient: LiveQueryClient = {
  execute,
  subscribe,
};

export const mobileTransactionClient: TransactionClient = {
  executeTransaction,
};
