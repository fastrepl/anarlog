import {
  AttachmentBackupGatewayError,
  createAttachmentBackupClient,
  isAttachmentBackupDeleteCancelled,
  isAttachmentBackupDependencyAppeared,
} from "@anlg/supabase/attachment-backups";
import { uploadPrivateAttachment } from "@anlg/supabase/storage";

import { retainSessionAudioReader } from "@/audio/audio-file-readers";
import {
  retireAllSupersededSessionAudio,
  retireSupersededSessionAudio,
} from "@/data/session-audio-retirement";
import {
  cleanupAttachmentUploadCache,
  describeAttachmentUpload,
  prepareAttachmentUpload,
  readAttachmentUploadRange,
} from "@/db/client";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";

import {
  attachmentUploadRetryDelayMs,
  isPermanentNativeUploadMessage,
  isPrivateAttachmentIdentity,
} from "./upload-policy";
import {
  MOBILE_ATTACHMENT_UPLOAD_PAUSED,
  type MobileAttachmentDeleteJob,
  type MobileAttachmentUploadCompletion,
  type MobileAttachmentUploadJob,
  mobileAttachmentUploadStore,
} from "./upload-store";

const MAX_JOBS_PER_PASS = 4;
const PASS_INTERVAL_MS = 20_000;

type AttachmentBackupClient = ReturnType<typeof createAttachmentBackupClient>;
type UploadStore = typeof mobileAttachmentUploadStore;

export type MobileAttachmentUploadBridge = {
  describeUpload: typeof describeAttachmentUpload;
  prepareUpload: typeof prepareAttachmentUpload;
  readUploadRange: typeof readAttachmentUploadRange;
  cleanupCache: typeof cleanupAttachmentUploadCache;
};

type RunnerDependencies = {
  client: AttachmentBackupClient;
  store: UploadStore;
  uploader: typeof uploadPrivateAttachment;
  supabaseUrl: string;
  bridge?: MobileAttachmentUploadBridge;
};

type RunnerState =
  | { readonly kind: "paused"; readonly initialized: boolean }
  | {
      readonly kind: "idle";
      readonly initialized: boolean;
      readonly timer: ReturnType<typeof setTimeout> | undefined;
    }
  | {
      readonly kind: "running";
      readonly initialized: boolean;
      readonly controller: AbortController;
      readonly runAgain: boolean;
    }
  | { readonly kind: "stopped" };

const defaultBridge: MobileAttachmentUploadBridge = {
  describeUpload: describeAttachmentUpload,
  prepareUpload: prepareAttachmentUpload,
  readUploadRange: readAttachmentUploadRange,
  cleanupCache: cleanupAttachmentUploadCache,
};

let requestActiveRunner: (() => void) | null = null;

export function requestMobileAttachmentUploads(): void {
  requestActiveRunner?.();
}

export function activateMobileAttachmentUploads(
  input: (
    | { accessToken: string; getAccessToken?: never }
    | { getAccessToken: () => string; accessToken?: never }
  ) & {
    onActivity?: () => void;
  },
): {
  resume: () => void;
  pause: () => void;
  stop: () => void;
} {
  const getAccessToken = input.getAccessToken ?? (() => input.accessToken);
  const dependencies: RunnerDependencies = {
    client: createAttachmentBackupClient({
      apiBaseUrl: env.apiUrl,
      getAccessToken,
    }),
    store: mobileAttachmentUploadStore,
    uploader: uploadPrivateAttachment,
    supabaseUrl: env.supabaseUrl,
    bridge: defaultBridge,
  };
  let state: RunnerState = { kind: "paused", initialized: false };

  const schedule = () => {
    if (state.kind !== "idle") return;
    if (state.timer !== undefined) clearTimeout(state.timer);
    state = {
      kind: "idle",
      initialized: state.initialized,
      timer: setTimeout(request, PASS_INTERVAL_MS),
    };
  };

  const tick = async () => {
    if (state.kind !== "idle") return;
    if (state.timer !== undefined) clearTimeout(state.timer);
    const controller = new AbortController();
    let initialized = state.initialized;
    let shouldRunAgain = false;
    state = {
      kind: "running",
      initialized,
      controller,
      runAgain: false,
    };

    try {
      if (!initialized) {
        await dependencies.store.resetInterrupted();
        initialized = true;
        if (state.kind === "running" && state.controller === controller) {
          state = { ...state, initialized: true };
        }
        void retireAllSupersededSessionAudio().catch(() => {});
      }
      const processed = await runMobileAttachmentUploadPass(
        dependencies,
        controller.signal,
        input.onActivity,
      );
      if (processed >= MAX_JOBS_PER_PASS) shouldRunAgain = true;
    } catch (error) {
      if (!controller.signal.aborted) {
        captureOperationalError(error, {
          operation: "attachment_upload_pass",
          level: "warning",
        });
      }
    } finally {
      input.onActivity?.();
    }

    if (state.kind !== "running" || state.controller !== controller) {
      return;
    }
    const runAgain = shouldRunAgain || state.runAgain;
    state = { kind: "idle", initialized, timer: undefined };
    if (runAgain) {
      void tick();
    } else {
      schedule();
    }
  };

  function request() {
    if (state.kind === "stopped" || state.kind === "paused") return;
    if (state.kind === "running") {
      state = { ...state, runAgain: true };
      return;
    }
    void tick();
  }

  const pause = () => {
    if (state.kind === "stopped" || state.kind === "paused") return;
    if (state.kind === "idle") {
      if (state.timer !== undefined) clearTimeout(state.timer);
      state = { kind: "paused", initialized: state.initialized };
      return;
    }
    const { controller, initialized } = state;
    state = { kind: "paused", initialized };
    controller.abort(abortError("Attachment upload paused"));
  };

  const stop = () => {
    if (state.kind === "stopped") return;
    if (state.kind === "idle" && state.timer !== undefined) {
      clearTimeout(state.timer);
    }
    const runningController =
      state.kind === "running" ? state.controller : undefined;
    state = { kind: "stopped" };
    runningController?.abort(abortError("Attachment upload paused"));
    if (requestActiveRunner === request) requestActiveRunner = null;
  };
  requestActiveRunner = request;

  return {
    resume: () => {
      if (state.kind === "stopped") return;
      if (state.kind === "paused") {
        state = {
          kind: "idle",
          initialized: state.initialized,
          timer: undefined,
        };
      }
      request();
    },
    pause,
    stop,
  };
}

export async function runMobileAttachmentUploadPass(
  dependencies: RunnerDependencies,
  signal?: AbortSignal,
  onJobClaimed?: () => void,
): Promise<number> {
  if (signal?.aborted) return 0;
  await dependencies.store.reconcile();
  let processedUploads = 0;
  while (processedUploads < MAX_JOBS_PER_PASS && !signal?.aborted) {
    const job = await dependencies.store.claimNext();
    if (!job) break;
    onJobClaimed?.();
    const isSessionAudio =
      job.attachmentId === `session-audio:${job.sessionId}`;
    const releaseReader =
      isSessionAudio && job.localRelativePath
        ? retainSessionAudioReader(job.sessionId, job.localRelativePath)
        : null;
    try {
      await runMobileAttachmentUpload(dependencies, job, signal);
    } catch (error) {
      await persistFailure(dependencies.store, job, error, signal?.aborted);
    } finally {
      releaseReader?.();
      if (isSessionAudio) {
        void retireSupersededSessionAudio(job.sessionId).catch(() => {});
      }
    }
    processedUploads += 1;
  }

  const processedDeletes = await runMobileAttachmentDeletePass(
    dependencies,
    signal,
    onJobClaimed,
  );
  return processedUploads + processedDeletes;
}

export async function runMobileAttachmentDeletePass(
  dependencies: Pick<RunnerDependencies, "client" | "store">,
  signal?: AbortSignal,
  onJobClaimed?: () => void,
): Promise<number> {
  let processedDeletes = 0;
  while (processedDeletes < MAX_JOBS_PER_PASS && !signal?.aborted) {
    const deleteJob = await dependencies.store.claimNextDelete();
    if (!deleteJob) break;
    onJobClaimed?.();
    try {
      await runMobileAttachmentDelete(dependencies, deleteJob, signal);
    } catch (error) {
      await persistDeleteFailure(
        dependencies.store,
        deleteJob,
        error,
        signal?.aborted,
      );
    }
    processedDeletes += 1;
  }
  return processedDeletes;
}

async function runMobileAttachmentDelete(
  dependencies: Pick<RunnerDependencies, "client" | "store">,
  job: MobileAttachmentDeleteJob,
  signal?: AbortSignal,
): Promise<void> {
  throwIfAborted(signal);
  const stillOrphaned = await dependencies.store.isDeleteStillOrphaned(job);
  if (!stillOrphaned) {
    await dependencies.store.completeDelete(job);
    return;
  }

  try {
    await dependencies.client.scheduleDelete(
      {
        objectKey: job.objectKey,
        attachmentRef: job.attachmentRef,
        versionRef: job.versionRef,
        deleteRequestId: job.id,
      },
      signal,
    );
  } catch (error) {
    if (
      !isAttachmentBackupDependencyAppeared(error) &&
      !isAttachmentBackupDeleteCancelled(error) &&
      !isAttachmentBackupNotFound(error)
    ) {
      throw error;
    }
  }
  await dependencies.store.completeDelete(job);
}

async function runMobileAttachmentUpload(
  dependencies: RunnerDependencies,
  job: MobileAttachmentUploadJob,
  signal?: AbortSignal,
): Promise<void> {
  const bridge = dependencies.bridge ?? defaultBridge;
  throwIfAborted(signal);
  if (
    !job.cloudSyncEnabled ||
    job.attachmentDeleted ||
    job.localAvailability !== "present" ||
    !job.attachmentVersionMatches ||
    job.currentObjectKey
  ) {
    await dependencies.store.completeWithoutTransfer(job);
    if (job.cacheId) await cleanupCache(bridge, job, job.cacheId);
    return;
  }

  const descriptor = await bridge.describeUpload(
    job.id,
    job.attemptCount,
    signal,
  );
  throwIfAborted(signal);
  const reservation = await dependencies.client.reserve(descriptor, signal);
  validateReservation(reservation, descriptor);
  await dependencies.store.setReservation(job, reservation);

  const deleteRefs = {
    attachmentRef: descriptor.attachmentRef,
    versionRef: descriptor.versionRef,
  };

  if (
    reservation.objectState === "current" ||
    reservation.objectState === "ready"
  ) {
    const eligibility = await dependencies.store.inspectEligibility(job);
    if (eligibility !== "eligible") {
      if (reservation.objectState === "current") {
        // The remote object is already promoted as current on the server.
        // Record completion via complete() so an orphan delete job is
        // atomically enqueued instead of silently abandoning it.
        const completion = await dependencies.store.complete(
          job,
          reservation.objectKey,
          deleteRefs,
        );
        handleUploadCompletion(completion);
      } else {
        // Unpromoted `ready` reservations are rejected by the current-only
        // deletion scheduler and are reaped automatically by server cleanup.
        await dependencies.store.completeWithoutTransfer(job);
        if (eligibility === "version_changed") {
          requestMobileAttachmentUploads();
        }
      }
      if (job.cacheId) await cleanupCache(bridge, job, job.cacheId);
      return;
    }
    const objectKey =
      reservation.objectState === "current"
        ? reservation.objectKey
        : await promoteUpload(
            dependencies.client,
            descriptor.attachmentRef,
            descriptor.versionRef,
            reservation.objectKey,
            signal,
          );
    const completion = await dependencies.store.complete(
      job,
      objectKey,
      deleteRefs,
    );
    handleUploadCompletion(completion);
    if (job.cacheId) await cleanupCache(bridge, job, job.cacheId);
    return;
  }

  let cacheId: string | undefined;
  try {
    const prepared = await bridge.prepareUpload(
      {
        jobId: job.id,
        attemptCount: job.attemptCount,
        objectId: reservation.objectId,
        objectKey: reservation.objectKey,
      },
      signal,
    );
    cacheId = prepared.cacheId;
    if (prepared.ciphertextSizeBytes !== descriptor.ciphertextSizeBytes) {
      throw new PermanentAttachmentUploadError(
        "Prepared upload size did not match the reserved attachment",
      );
    }
    const grant = await dependencies.client.grantUpload(
      {
        objectKey: reservation.objectKey,
        ciphertextSha256: prepared.ciphertextSha256,
      },
      signal,
    );
    validateGrant(grant, reservation, prepared, descriptor.formatVersion);

    if (grant.uploadToken) {
      await dependencies.store.markPhase(job, "transferring");
      throwIfAborted(signal);
      const upload = dependencies.uploader({
        objectKey: grant.objectKey,
        signedUploadToken: grant.uploadToken,
        ciphertextSha256: prepared.ciphertextSha256,
        ciphertextSizeBytes: prepared.ciphertextSizeBytes,
        supabaseUrl: dependencies.supabaseUrl,
        readRange: (start, end) =>
          bridge.readUploadRange(
            {
              jobId: job.id,
              attemptCount: job.attemptCount,
              cacheId: prepared.cacheId,
              start,
              end,
            },
            signal,
          ),
      });
      const abortUpload = () => void upload.abort();
      signal?.addEventListener("abort", abortUpload, { once: true });
      try {
        await upload.promise;
      } finally {
        signal?.removeEventListener("abort", abortUpload);
      }
    }

    throwIfAborted(signal);
    const eligibility = await dependencies.store.inspectEligibility(job);
    if (eligibility === "opted_out_or_deleted") {
      // Do not finalize or promote an unfinalized reservation after opt-out or
      // tombstone; unfinalized uploads expire without becoming private backups.
      await dependencies.store.completeWithoutTransfer(job);
      return;
    }
    if (eligibility === "version_changed") {
      await dependencies.store.completeWithoutTransfer(job);
      requestMobileAttachmentUploads();
      return;
    }

    await dependencies.store.markPhase(job, "finalizing");
    await dependencies.client.finalize(reservation.objectKey, signal);
    const objectKey = await promoteUpload(
      dependencies.client,
      descriptor.attachmentRef,
      descriptor.versionRef,
      reservation.objectKey,
      signal,
    );
    const completion = await dependencies.store.complete(
      job,
      objectKey,
      deleteRefs,
    );
    handleUploadCompletion(completion);
  } finally {
    if (cacheId) await cleanupCache(bridge, job, cacheId);
  }
}

function handleUploadCompletion(
  completion: MobileAttachmentUploadCompletion,
): void {
  switch (completion.outcome) {
    case "committed":
      return;
    case "orphaned_by_opt_out_or_delete":
      return;
    case "superseded":
      requestMobileAttachmentUploads();
      return;
  }
}

async function promoteUpload(
  client: AttachmentBackupClient,
  attachmentRef: string,
  versionRef: string,
  candidateObjectKey: string,
  signal?: AbortSignal,
): Promise<string> {
  const current = await client.head(attachmentRef, signal);
  if (current?.versionRef === versionRef) return current.objectKey;

  try {
    const promoted = await client.promote(
      {
        objectKey: candidateObjectKey,
        expectedCurrentObjectKey: current?.objectKey ?? null,
      },
      signal,
    );
    if (promoted.currentVersionRef !== versionRef) {
      throw new PermanentAttachmentUploadError(
        "Promoted attachment version did not match the local recording",
      );
    }
    return promoted.currentObjectKey;
  } catch (error) {
    if (
      !(error instanceof AttachmentBackupGatewayError) ||
      error.status !== 409
    ) {
      throw error;
    }
    const raced = await client.head(attachmentRef, signal);
    if (raced?.versionRef === versionRef) return raced.objectKey;
    throw error;
  }
}

function validateReservation(
  reservation: Awaited<ReturnType<AttachmentBackupClient["reserve"]>>,
  descriptor: Awaited<ReturnType<typeof describeAttachmentUpload>>,
) {
  if (
    !isPrivateAttachmentIdentity(reservation.objectId, reservation.objectKey) ||
    !["reserved", "ready", "current"].includes(reservation.objectState) ||
    reservation.ciphertextSizeBytes !== descriptor.ciphertextSizeBytes ||
    reservation.formatVersion !== descriptor.formatVersion
  ) {
    throw new PermanentAttachmentUploadError(
      "Upload reservation did not match the local recording",
    );
  }
}

function validateGrant(
  grant: Awaited<ReturnType<AttachmentBackupClient["grantUpload"]>>,
  reservation: Awaited<ReturnType<AttachmentBackupClient["reserve"]>>,
  prepared: Awaited<ReturnType<typeof prepareAttachmentUpload>>,
  formatVersion: number,
) {
  if (
    grant.objectId !== reservation.objectId ||
    grant.objectKey !== reservation.objectKey ||
    grant.ciphertextSha256 !== prepared.ciphertextSha256 ||
    grant.ciphertextSizeBytes !== prepared.ciphertextSizeBytes ||
    grant.formatVersion !== formatVersion
  ) {
    throw new PermanentAttachmentUploadError(
      "Upload grant referenced a different attachment object",
    );
  }
}

async function persistFailure(
  store: UploadStore,
  job: MobileAttachmentUploadJob,
  error: unknown,
  aborted = false,
) {
  const message = error instanceof Error ? error.message : String(error);
  if (aborted) {
    await store.retry(job, MOBILE_ATTACHMENT_UPLOAD_PAUSED, new Date());
    return;
  }
  if (isPermanentFailure(error)) {
    await store.fail(job, message);
    return;
  }
  const status =
    error instanceof AttachmentBackupGatewayError ? error.status : undefined;
  await store.retry(
    job,
    message,
    new Date(
      Date.now() + attachmentUploadRetryDelayMs(job.attemptCount, status),
    ),
  );
}

async function persistDeleteFailure(
  store: UploadStore,
  job: MobileAttachmentDeleteJob,
  error: unknown,
  aborted = false,
) {
  const message = error instanceof Error ? error.message : String(error);
  if (aborted) {
    await store.retryDelete(job, MOBILE_ATTACHMENT_UPLOAD_PAUSED, new Date());
    return;
  }
  if (
    error instanceof AttachmentBackupGatewayError &&
    (error.status === 400 || error.status === 404)
  ) {
    await store.failDelete(job, message);
    return;
  }
  const status =
    error instanceof AttachmentBackupGatewayError ? error.status : undefined;
  await store.retryDelete(
    job,
    message,
    new Date(
      Date.now() + attachmentUploadRetryDelayMs(job.attemptCount, status),
    ),
  );
}

function isAttachmentBackupNotFound(error: unknown): boolean {
  return (
    error instanceof AttachmentBackupGatewayError &&
    error.status === 404 &&
    error.code === "attachment_backup_not_found"
  );
}

function isPermanentFailure(error: unknown): boolean {
  if (error instanceof PermanentAttachmentUploadError) return true;
  if (error instanceof AttachmentBackupGatewayError) {
    return [400, 404, 507].includes(error.status);
  }
  return (
    error instanceof Error && isPermanentNativeUploadMessage(error.message)
  );
}

async function cleanupCache(
  bridge: MobileAttachmentUploadBridge,
  job: MobileAttachmentUploadJob,
  cacheId: string,
) {
  try {
    await bridge.cleanupCache({
      jobId: job.id,
      attemptCount: job.attemptCount,
      cacheId,
    });
  } catch (error) {
    captureOperationalError(error, {
      operation: "attachment_upload_cache_cleanup",
      level: "warning",
    });
  }
}

function throwIfAborted(signal?: AbortSignal) {
  if (!signal?.aborted) return;
  throw signal.reason ?? abortError("Attachment upload aborted");
}

function abortError(message: string) {
  const error = new Error(message);
  error.name = "AbortError";
  return error;
}

class PermanentAttachmentUploadError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PermanentAttachmentUploadError";
  }
}
