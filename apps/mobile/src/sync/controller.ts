export type MobileSyncPhase =
  | "inactive"
  | "starting"
  | "approval_pending"
  | "ready"
  | "error"
  | "device_limit"
  | "identity_mismatch"
  | "not_entitled"
  | "reauth_required"
  | "account_mismatch";

export type MobileSyncSnapshot = {
  phase: MobileSyncPhase;
  accountUserId: string | null;
  hasRecoveryKey: boolean;
  running: boolean;
  syncingNow: boolean;
  hasUnsentChanges: boolean | null;
  lastSyncAtMs: number | null;
  errorMessage: string | null;
  consecutiveFailures: number;
};

export type MobileSyncSession = {
  apiUrl: string;
  accessToken: string;
  accountUserId: string;
};

export type MobileSyncActivity = {
  atMs: number;
  status: Omit<MobileSyncSnapshot, "accountUserId" | "hasRecoveryKey">;
};

type NativeSyncStatus = {
  configured: boolean;
  running: boolean;
  has_unsent_changes: boolean | null;
  last_sync_at_ms: number | null;
  last_error: string | null;
  consecutive_failures: number;
};

type ControllerDependencies = {
  readRecoveryKey: (accountUserId: string) => Promise<string | null>;
  saveRecoveryKey: (
    accountUserId: string,
    recoveryKey: string,
  ) => Promise<void>;
  deleteRecoveryKey: (accountUserId: string) => Promise<void>;
  generateRecoveryKey: () => Promise<string>;
  inspectRecoveryKey: (
    recoveryKey: string,
  ) => Promise<{ keyId: string; memberPublicKey: string }>;
  claimIdentity: (session: MobileSyncSession, keyId: string) => Promise<void>;
  getDevice: () => Promise<{
    fingerprint?: string | null;
    name?: string | null;
  }>;
  enrollDevice: (
    session: MobileSyncSession,
    device: { fingerprint?: string | null; name?: string | null },
  ) => Promise<
    | { status: "pending" }
    | { status: "first_device" }
    | {
        status: "recovered";
        recoveryKey: string;
        completeEnrollment: (session?: MobileSyncSession) => Promise<void>;
      }
  >;
  bootstrap: (
    session: MobileSyncSession,
    recoveryKey: string,
    device: { fingerprint?: string | null; name?: string | null },
  ) => Promise<"configured" | "account_mismatch">;
  shareEnrollments: (
    session: MobileSyncSession,
    signal: AbortSignal,
  ) => Promise<void>;
  stop: () => Promise<void>;
  syncNow: () => Promise<void>;
  getStatus: () => Promise<NativeSyncStatus>;
  reportError: (error: unknown, operation: string) => void;
};

type ControllerTimers = {
  setInterval: typeof setInterval;
  clearInterval: typeof clearInterval;
  setTimeout: typeof setTimeout;
  clearTimeout: typeof clearTimeout;
};

type SyncSettleOptions = {
  intervalMs: number;
  timeoutMs: number;
};

type StartingStage =
  | "stopping_previous"
  | "reading_key"
  | "enrolling"
  | "committing_enrollment"
  | "bootstrapping";

type FailedSyncPhase =
  | "error"
  | "device_limit"
  | "identity_mismatch"
  | "not_entitled"
  | "reauth_required"
  | "account_mismatch";

type ControllerLifecycle =
  | { readonly state: "inactive"; readonly generation: number }
  | {
      readonly state: "starting";
      readonly activationOwner: number;
      readonly generation: number;
      session: MobileSyncSession;
      stage: StartingStage;
      pendingTokenRefresh: boolean;
    }
  | {
      readonly state: "approval_pending";
      readonly activationOwner: number;
      readonly generation: number;
      session: MobileSyncSession;
    }
  | {
      readonly state: "ready";
      readonly activationOwner: number;
      readonly generation: number;
      session: MobileSyncSession;
    }
  | {
      readonly state: "failed";
      readonly activationOwner: number;
      readonly generation: number;
      session: MobileSyncSession;
      readonly phase: FailedSyncPhase;
    };

const initialSnapshot: MobileSyncSnapshot = {
  phase: "inactive",
  accountUserId: null,
  hasRecoveryKey: false,
  running: false,
  syncingNow: false,
  hasUnsentChanges: null,
  lastSyncAtMs: null,
  errorMessage: null,
  consecutiveFailures: 0,
};

const errorPhases = new Set<FailedSyncPhase>([
  "device_limit",
  "identity_mismatch",
  "not_entitled",
  "reauth_required",
]);

function errorPhase(error: unknown): FailedSyncPhase {
  if (!error || typeof error !== "object" || !("code" in error)) {
    return "error";
  }
  const code = (error as { code?: unknown }).code;
  return typeof code === "string" && errorPhases.has(code as FailedSyncPhase)
    ? (code as FailedSyncPhase)
    : "error";
}

function errorMessage(error: unknown): string {
  return error instanceof Error
    ? error.message
    : "Cloud sync is temporarily unavailable.";
}

export class MobileSyncController {
  private snapshot = initialSnapshot;
  private activity: MobileSyncActivity[] = [];
  private readonly listeners = new Set<() => void>();
  private nextActivationOwner = 0;
  private generation = 0;
  private lifecycle: ControllerLifecycle = { state: "inactive", generation: 0 };
  private enrollmentController: AbortController | null = null;
  private operationQueue: Promise<void> = Promise.resolve();
  private activeSync: Promise<void> | null = null;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly dependencies: ControllerDependencies;
  private readonly pollIntervalMs: number;
  private readonly retryDelayMs: number;
  private readonly timers: ControllerTimers;
  private readonly settle: SyncSettleOptions;

  constructor(
    dependencies: ControllerDependencies,
    pollIntervalMs = 5_000,
    retryDelayMs = 15_000,
    timers: ControllerTimers = {
      setInterval,
      clearInterval,
      setTimeout,
      clearTimeout,
    },
    settle: SyncSettleOptions = { intervalMs: 500, timeoutMs: 15_000 },
  ) {
    this.dependencies = dependencies;
    this.pollIntervalMs = pollIntervalMs;
    this.retryDelayMs = retryDelayMs;
    this.timers = timers;
    this.settle = settle;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getSnapshot = (): MobileSyncSnapshot => this.snapshot;

  getActivity = (): readonly MobileSyncActivity[] => this.activity;

  activate(session: MobileSyncSession): () => void {
    this.nextActivationOwner += 1;
    const activationOwner = this.nextActivationOwner;
    this.startAttempt(activationOwner, session);
    return () => {
      if (
        this.lifecycle.state !== "inactive" &&
        this.lifecycle.activationOwner === activationOwner
      ) {
        this.suspend();
      }
    };
  }

  private startAttempt(
    activationOwner: number,
    session: MobileSyncSession,
  ): void {
    this.generation += 1;
    const generation = this.generation;
    const hasRecoveryKey =
      this.snapshot.accountUserId === session.accountUserId &&
      this.snapshot.hasRecoveryKey;
    this.lifecycle = {
      state: "starting",
      activationOwner,
      generation,
      session,
      stage: "stopping_previous",
      pendingTokenRefresh: false,
    };
    this.clearTimers();
    this.activeSync = null;
    this.update({
      ...initialSnapshot,
      phase: "starting",
      accountUserId: session.accountUserId,
      hasRecoveryKey,
    });
    this.enqueue(async () => this.start(activationOwner, generation, session));
  }

  updateAccessToken(session: MobileSyncSession): void {
    if (this.lifecycle.state === "inactive") return;
    if (this.lifecycle.session.accountUserId !== session.accountUserId) return;
    if (
      this.lifecycle.session.accessToken === session.accessToken &&
      this.lifecycle.session.apiUrl === session.apiUrl
    ) {
      return;
    }

    this.lifecycle.session = session;
    if (this.lifecycle.state === "starting") {
      if (this.lifecycle.stage === "bootstrapping") {
        this.lifecycle.pendingTokenRefresh = true;
      }
      return;
    }
    if (this.lifecycle.state === "ready") {
      const { activationOwner, generation } = this.lifecycle;
      this.enrollmentController?.abort();
      this.enrollmentController = null;
      this.enqueue(async () =>
        this.rebootstrapWithCurrentToken(activationOwner, generation),
      );
      return;
    }
    if (
      this.lifecycle.state === "failed" &&
      this.lifecycle.phase === "reauth_required"
    ) {
      this.startAttempt(this.lifecycle.activationOwner, session);
    }
  }

  suspend(): void {
    this.generation += 1;
    this.lifecycle = { state: "inactive", generation: this.generation };
    this.clearTimers();
    this.activeSync = null;
    this.update({
      ...initialSnapshot,
      accountUserId: this.snapshot.accountUserId,
      hasRecoveryKey: this.snapshot.hasRecoveryKey,
    });
    this.enqueue(async () => {
      await this.stopSafely();
    });
  }

  retry(): void {
    if (this.lifecycle.state !== "inactive") {
      this.startAttempt(this.lifecycle.activationOwner, this.lifecycle.session);
    }
  }

  syncNow(): Promise<void> {
    if (this.activeSync) return this.activeSync;
    if (this.snapshot.phase !== "ready") return Promise.resolve();
    const sync = this.runSyncNow().finally(() => {
      if (this.activeSync === sync) this.activeSync = null;
    });
    this.activeSync = sync;
    return sync;
  }

  private activeSessionFor(accountUserId: string): MobileSyncSession | null {
    if (this.lifecycle.state === "inactive") return null;
    return this.lifecycle.session.accountUserId === accountUserId
      ? this.lifecycle.session
      : null;
  }

  private setStartingStage(generation: number, stage: StartingStage): void {
    if (
      this.lifecycle.state === "starting" &&
      this.lifecycle.generation === generation
    ) {
      this.lifecycle.stage = stage;
    }
  }

  private async runSyncNow(): Promise<void> {
    const generation = this.generation;
    const before = this.snapshot;
    this.update({ ...this.snapshot, syncingNow: true, errorMessage: null });
    try {
      await this.dependencies.syncNow();
      await this.waitForSyncRound(generation, before);
    } catch (error) {
      this.dependencies.reportError(error, "mobile_sync_now");
      if (generation === this.generation) {
        this.update({
          ...this.snapshot,
          errorMessage: errorMessage(error),
        });
      }
    } finally {
      if (generation === this.generation) {
        this.update({ ...this.snapshot, syncingNow: false });
      }
    }
  }

  private enqueue(operation: () => Promise<void>): void {
    this.operationQueue = this.operationQueue.then(operation, operation);
  }

  private async start(
    activationOwner: number,
    generation: number,
    initialSession: MobileSyncSession,
  ): Promise<void> {
    await this.stopSafely();
    if (generation !== this.generation) return;

    const accountUserId = initialSession.accountUserId;
    let lastUsedSession =
      this.activeSessionFor(accountUserId) ?? initialSession;
    let generatedIdentity = false;
    let hasRecoveryKey =
      this.snapshot.accountUserId === accountUserId &&
      this.snapshot.hasRecoveryKey;
    try {
      this.setStartingStage(generation, "reading_key");
      let recoveryKey = await this.dependencies.readRecoveryKey(accountUserId);
      if (generation !== this.generation) return;
      if (!recoveryKey) {
        const device = await this.dependencies.getDevice();
        if (generation !== this.generation) return;
        this.setStartingStage(generation, "enrolling");
        lastUsedSession =
          this.activeSessionFor(accountUserId) ?? lastUsedSession;
        const enrollment = await this.dependencies.enrollDevice(
          lastUsedSession,
          device,
        );
        if (enrollment.status === "pending") {
          if (generation !== this.generation) return;
          this.lifecycle = {
            state: "approval_pending",
            activationOwner,
            generation,
            session: this.activeSessionFor(accountUserId) ?? lastUsedSession,
          };
          this.update({
            ...initialSnapshot,
            phase: "approval_pending",
            accountUserId,
          });
          this.scheduleRetry(activationOwner, generation);
          return;
        }
        if (enrollment.status === "first_device") {
          if (generation !== this.generation) return;
          generatedIdentity = true;
          this.setStartingStage(generation, "committing_enrollment");
          recoveryKey = await this.dependencies.generateRecoveryKey();
          if (generation !== this.generation) return;
          const identity =
            await this.dependencies.inspectRecoveryKey(recoveryKey);
          if (generation !== this.generation) return;
          lastUsedSession =
            this.activeSessionFor(accountUserId) ?? lastUsedSession;
          await this.storeAndClaimIdentity(
            lastUsedSession,
            recoveryKey,
            identity.keyId,
          );
          if (generation !== this.generation) return;
        } else {
          // A recovered enrollment carries a one-time sealed key package. If a
          // same-account JWT rotation remounted the controller while this
          // request was in flight, finish persisting, claiming, and consuming
          // it with the latest same-account token before yielding the queue so
          // the next generation reads the saved key instead of racing a second
          // enrollment.
          const activeForAccount = this.activeSessionFor(accountUserId);
          if (!activeForAccount) return;
          this.setStartingStage(generation, "committing_enrollment");
          recoveryKey = enrollment.recoveryKey;
          const identity =
            await this.dependencies.inspectRecoveryKey(recoveryKey);
          const claimSession = this.activeSessionFor(accountUserId);
          if (!claimSession) return;
          lastUsedSession = claimSession;
          await this.storeAndClaimIdentity(
            claimSession,
            recoveryKey,
            identity.keyId,
          );
          const consumeSession =
            this.activeSessionFor(accountUserId) ?? claimSession;
          await enrollment.completeEnrollment(consumeSession);
          if (generation !== this.generation) return;
        }
        hasRecoveryKey = true;
        this.update({
          ...initialSnapshot,
          phase: "starting",
          accountUserId,
          hasRecoveryKey: true,
        });
      }
      hasRecoveryKey = true;
      this.update({
        ...initialSnapshot,
        phase: "starting",
        accountUserId,
        hasRecoveryKey: true,
      });

      const device = await this.dependencies.getDevice();
      if (generation !== this.generation) return;

      let result: "configured" | "account_mismatch";
      for (;;) {
        this.setStartingStage(generation, "bootstrapping");
        if (
          this.lifecycle.state === "starting" &&
          this.lifecycle.generation === generation
        ) {
          this.lifecycle.pendingTokenRefresh = false;
        }
        lastUsedSession =
          this.activeSessionFor(accountUserId) ?? lastUsedSession;
        result = await this.dependencies.bootstrap(
          lastUsedSession,
          recoveryKey,
          device,
        );
        if (generation !== this.generation) return;
        if (
          result === "configured" &&
          this.lifecycle.state === "starting" &&
          this.lifecycle.generation === generation &&
          this.lifecycle.pendingTokenRefresh
        ) {
          continue;
        }
        break;
      }

      if (result === "account_mismatch") {
        this.lifecycle = {
          state: "failed",
          activationOwner,
          generation,
          session: this.activeSessionFor(accountUserId) ?? lastUsedSession,
          phase: "account_mismatch",
        };
        this.update({
          ...initialSnapshot,
          phase: "account_mismatch",
          accountUserId,
          hasRecoveryKey: true,
        });
        return;
      }

      this.lifecycle = {
        state: "ready",
        activationOwner,
        generation,
        session: this.activeSessionFor(accountUserId) ?? lastUsedSession,
      };
      this.update({
        ...initialSnapshot,
        phase: "ready",
        accountUserId,
        hasRecoveryKey: true,
        running: true,
      });
      await this.refreshStatus(generation);
      if (generation !== this.generation) return;
      this.startPolling(generation);
      void this.shareEnrollments(generation);
    } catch (error) {
      if (generation !== this.generation) return;
      const phase = errorPhase(error);
      const latestSession = this.activeSessionFor(accountUserId);
      if (
        phase === "reauth_required" &&
        latestSession &&
        (latestSession.accessToken !== lastUsedSession.accessToken ||
          latestSession.apiUrl !== lastUsedSession.apiUrl)
      ) {
        this.startAttempt(activationOwner, latestSession);
        return;
      }
      if (generatedIdentity && phase === "identity_mismatch") {
        this.lifecycle = {
          state: "approval_pending",
          activationOwner,
          generation,
          session: latestSession ?? lastUsedSession,
        };
        this.update({
          ...initialSnapshot,
          phase: "approval_pending",
          accountUserId,
        });
        this.scheduleRetry(activationOwner, generation);
        return;
      }
      this.dependencies.reportError(error, "mobile_sync_start");
      this.lifecycle = {
        state: "failed",
        activationOwner,
        generation,
        session: latestSession ?? lastUsedSession,
        phase,
      };
      this.update({
        ...initialSnapshot,
        phase,
        accountUserId,
        hasRecoveryKey,
        errorMessage: errorMessage(error),
      });
      if (phase === "error") {
        this.scheduleRetry(activationOwner, generation);
      }
    }
  }

  private async rebootstrapWithCurrentToken(
    activationOwner: number,
    generation: number,
  ): Promise<void> {
    if (generation !== this.generation || this.lifecycle.state !== "ready") {
      return;
    }
    const session = this.lifecycle.session;
    let attemptedSession = session;
    try {
      const recoveryKey = await this.dependencies.readRecoveryKey(
        session.accountUserId,
      );
      if (generation !== this.generation || this.lifecycle.state !== "ready") {
        return;
      }
      if (!recoveryKey) {
        this.startAttempt(activationOwner, this.lifecycle.session);
        return;
      }
      const device = await this.dependencies.getDevice();
      if (generation !== this.generation || this.lifecycle.state !== "ready") {
        return;
      }
      attemptedSession = this.lifecycle.session;
      const result = await this.dependencies.bootstrap(
        attemptedSession,
        recoveryKey,
        device,
      );
      if (generation !== this.generation || this.lifecycle.state !== "ready") {
        return;
      }
      if (result === "account_mismatch") {
        this.clearTimers();
        this.lifecycle = {
          state: "failed",
          activationOwner,
          generation,
          session: this.lifecycle.session,
          phase: "account_mismatch",
        };
        this.update({
          ...initialSnapshot,
          phase: "account_mismatch",
          accountUserId: attemptedSession.accountUserId,
          hasRecoveryKey: true,
        });
        return;
      }
      await this.refreshStatus(generation);
      if (generation !== this.generation) return;
      void this.shareEnrollments(generation);
    } catch (error) {
      if (generation !== this.generation || this.lifecycle.state !== "ready") {
        return;
      }
      const phase = errorPhase(error);
      const currentSession = this.lifecycle.session;
      if (
        phase === "reauth_required" &&
        (currentSession.accessToken !== attemptedSession.accessToken ||
          currentSession.apiUrl !== attemptedSession.apiUrl)
      ) {
        return;
      }
      this.dependencies.reportError(error, "mobile_sync_token_refresh");
      this.clearTimers();
      this.lifecycle = {
        state: "failed",
        activationOwner,
        generation,
        session: currentSession,
        phase,
      };
      this.update({
        ...initialSnapshot,
        phase,
        accountUserId: session.accountUserId,
        hasRecoveryKey: true,
        errorMessage: errorMessage(error),
      });
      if (phase === "error") {
        this.scheduleRetry(activationOwner, generation);
      }
    }
  }

  private async refreshStatus(generation: number): Promise<void> {
    try {
      const status = await this.dependencies.getStatus();
      if (generation !== this.generation) return;
      this.applyStatus(status);
    } catch (error) {
      this.dependencies.reportError(error, "mobile_sync_status");
    }
  }

  private applyStatus(status: NativeSyncStatus): void {
    this.update({
      ...this.snapshot,
      phase: "ready",
      running: status.running,
      hasUnsentChanges: status.has_unsent_changes,
      lastSyncAtMs: status.last_sync_at_ms,
      errorMessage: status.last_error,
      consecutiveFailures: status.consecutive_failures,
    });
  }

  // The native E2EE runtime only queues a replica round on sync-now, so poll
  // status until that round records a result (or the wait times out).
  private async waitForSyncRound(
    generation: number,
    before: MobileSyncSnapshot,
  ): Promise<void> {
    const deadline = Date.now() + this.settle.timeoutMs;
    for (;;) {
      let status: NativeSyncStatus;
      try {
        status = await this.dependencies.getStatus();
      } catch (error) {
        this.dependencies.reportError(error, "mobile_sync_status");
        return;
      }
      if (generation !== this.generation) return;
      this.applyStatus(status);
      const settled =
        status.last_sync_at_ms !== before.lastSyncAtMs ||
        status.consecutive_failures !== before.consecutiveFailures;
      if (settled || Date.now() >= deadline) return;
      await new Promise<void>((resolve) =>
        this.timers.setTimeout(resolve, this.settle.intervalMs),
      );
    }
  }

  private startPolling(generation: number): void {
    if (this.pollIntervalMs <= 0) return;
    this.pollTimer = this.timers.setInterval(() => {
      void this.refreshStatus(generation);
      void this.shareEnrollments(generation);
    }, this.pollIntervalMs);
  }

  private async shareEnrollments(generation: number): Promise<void> {
    if (
      generation !== this.generation ||
      this.lifecycle.state !== "ready" ||
      this.enrollmentController ||
      !this.snapshot.running
    )
      return;
    const session = this.lifecycle.session;
    const controller = new AbortController();
    this.enrollmentController = controller;
    const timeout = this.timers.setTimeout(() => controller.abort(), 25_000);
    try {
      await this.dependencies.shareEnrollments(session, controller.signal);
    } catch (error) {
      if (!controller.signal.aborted)
        this.dependencies.reportError(error, "mobile_sync_enrollment_share");
    } finally {
      this.timers.clearTimeout(timeout);
      if (this.enrollmentController === controller)
        this.enrollmentController = null;
    }
  }

  private scheduleRetry(activationOwner: number, generation: number): void {
    if (this.retryDelayMs <= 0) return;
    this.retryTimer = this.timers.setTimeout(() => {
      if (
        generation === this.generation &&
        this.lifecycle.state !== "inactive" &&
        this.lifecycle.activationOwner === activationOwner
      ) {
        this.startAttempt(activationOwner, this.lifecycle.session);
      }
    }, this.retryDelayMs);
  }

  private async stopSafely(): Promise<void> {
    try {
      await this.dependencies.stop();
    } catch (error) {
      this.dependencies.reportError(error, "mobile_sync_stop");
    }
  }

  private async storeAndClaimIdentity(
    session: MobileSyncSession,
    recoveryKey: string,
    keyId: string,
  ): Promise<void> {
    const previousKey = await this.dependencies.readRecoveryKey(
      session.accountUserId,
    );
    await this.dependencies.saveRecoveryKey(session.accountUserId, recoveryKey);
    let claimStarted = false;
    try {
      const currentSession = this.activeSessionFor(session.accountUserId);
      if (!currentSession) {
        throw new Error("The signed-in account changed during sync setup.");
      }
      claimStarted = true;
      await this.dependencies.claimIdentity(currentSession, keyId);
    } catch (error) {
      // A lost response can follow a successful remote claim. Keep its key
      // unless the server definitively rejected it, so retries cannot lose data.
      if (claimStarted && errorPhase(error) === "error") throw error;
      try {
        if (previousKey) {
          await this.dependencies.saveRecoveryKey(
            session.accountUserId,
            previousKey,
          );
        } else {
          await this.dependencies.deleteRecoveryKey(session.accountUserId);
        }
      } catch (rollbackError) {
        this.dependencies.reportError(
          rollbackError,
          "mobile_sync_identity_rollback",
        );
      }
      throw error;
    }
  }

  private clearTimers(): void {
    this.enrollmentController?.abort();
    this.enrollmentController = null;
    if (this.pollTimer) this.timers.clearInterval(this.pollTimer);
    if (this.retryTimer) this.timers.clearTimeout(this.retryTimer);
    this.pollTimer = null;
    this.retryTimer = null;
  }

  private update(snapshot: MobileSyncSnapshot): void {
    const previous = this.snapshot;
    if (previous.accountUserId !== snapshot.accountUserId) {
      this.activity = [];
    }
    if (
      snapshot.accountUserId &&
      (previous.accountUserId !== snapshot.accountUserId ||
        previous.phase !== snapshot.phase ||
        previous.running !== snapshot.running ||
        previous.syncingNow !== snapshot.syncingNow ||
        previous.hasUnsentChanges !== snapshot.hasUnsentChanges ||
        previous.consecutiveFailures !== snapshot.consecutiveFailures ||
        Boolean(previous.errorMessage) !== Boolean(snapshot.errorMessage) ||
        previous.lastSyncAtMs !== snapshot.lastSyncAtMs)
    ) {
      this.activity = [
        {
          atMs: Date.now(),
          status: {
            phase: snapshot.phase,
            running: snapshot.running,
            syncingNow: snapshot.syncingNow,
            hasUnsentChanges: snapshot.hasUnsentChanges,
            lastSyncAtMs: snapshot.lastSyncAtMs,
            consecutiveFailures: snapshot.consecutiveFailures,
            // Native errors can contain request details; retain only known categories.
            errorMessage: snapshot.errorMessage
              ? snapshot.errorMessage.includes("E2EE witness request failed")
                ? "Encrypted sync request failed. Check your connection and try again."
                : "Sync operation failed."
              : null,
          },
        },
        ...this.activity,
      ].slice(0, 50);
    }
    this.snapshot = snapshot;
    for (const listener of this.listeners) listener();
  }
}
