import type {
  DeviceEnrollmentAttempt,
  DeviceEnrollmentVerification,
} from "./device-enrollment.ts";

export type MobileSyncPhase =
  | "inactive"
  | "starting"
  | "approval_pending"
  | "approval_denied"
  | "approval_interrupted"
  | "approval_cancelled"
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
  verification: (DeviceEnrollmentVerification & { finishing: boolean }) | null;
};

export type MobileSyncSession = {
  apiUrl: string;
  accessToken: string;
  accountUserId: string;
};

export type MobileSyncActivity = {
  atMs: number;
  status: Omit<
    MobileSyncSnapshot,
    "accountUserId" | "hasRecoveryKey" | "verification"
  >;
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
    attempt: DeviceEnrollmentAttempt,
  ) => Promise<
    | {
        status: "pending";
        verification: DeviceEnrollmentVerification | null;
      }
    | { status: "denied" }
    | { status: "interrupted" }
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
  | "approval_denied"
  | "approval_interrupted"
  | "approval_cancelled"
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
  verification: null,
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

// The server's answers about the account or this build. The phase or message
// already shows them to the person, so they are not failures to report.
function isExpectedOutcome(error: unknown): boolean {
  if (errorPhase(error) !== "error") return true;
  return (error as { code?: unknown } | null)?.code === "upgrade_required";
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
  private enrollmentAttempt: DeviceEnrollmentAttempt & { cancelled: boolean } =
    { nonce: null, approval: null, cancelled: false };
  private operationQueue: Promise<void> = Promise.resolve();
  private activeSync: Promise<void> | null = null;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly failingPolls = new Set<string>();
  private readonly dependencies: ControllerDependencies;
  private readonly pollIntervalMs: number;
  private readonly retryDelayMs: number;
  private readonly timers: ControllerTimers;
  private readonly settle: SyncSettleOptions;
  private readonly approvalPollMs: number;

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
    approvalPollMs = 3_000,
  ) {
    this.dependencies = dependencies;
    this.pollIntervalMs = pollIntervalMs;
    this.retryDelayMs = retryDelayMs;
    this.timers = timers;
    this.settle = settle;
    this.approvalPollMs = approvalPollMs;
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
    this.enrollmentAttempt = { nonce: null, approval: null, cancelled: false };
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
    options: { pollingApproval?: boolean; enteredRecoveryKey?: string } = {},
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
    if (!options.pollingApproval) {
      this.update({
        ...initialSnapshot,
        phase: "starting",
        accountUserId: session.accountUserId,
        hasRecoveryKey,
      });
    }
    this.enqueue(async () =>
      this.start(activationOwner, generation, session, options),
    );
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
      this.enrollmentAttempt = {
        nonce: null,
        approval: null,
        cancelled: false,
      };
      this.startAttempt(this.lifecycle.activationOwner, this.lifecycle.session);
    }
  }

  confirmEnrollmentCode(code: string): void {
    const approval = this.enrollmentAttempt.approval;
    if (
      this.lifecycle.state === "inactive" ||
      this.snapshot.phase !== "approval_pending" ||
      approval?.code !== code
    ) {
      return;
    }
    approval.confirmed = true;
    this.update({
      ...this.snapshot,
      verification: { code, confirmed: true, finishing: false },
    });
    if (this.lifecycle.state === "approval_pending") {
      this.startAttempt(
        this.lifecycle.activationOwner,
        this.lifecycle.session,
        {
          pollingApproval: true,
        },
      );
    }
  }

  cancelEnrollment(): void {
    if (
      this.lifecycle.state === "inactive" ||
      this.snapshot.phase !== "approval_pending" ||
      (this.lifecycle.state === "starting" &&
        this.lifecycle.stage === "committing_enrollment")
    ) {
      return;
    }
    this.enrollmentAttempt.cancelled = true;
    this.generation += 1;
    this.clearTimers();
    this.lifecycle = {
      state: "failed",
      activationOwner: this.lifecycle.activationOwner,
      generation: this.generation,
      session: this.lifecycle.session,
      phase: "approval_cancelled",
    };
    this.update({
      ...initialSnapshot,
      phase: "approval_cancelled",
      accountUserId: this.lifecycle.session.accountUserId,
    });
  }

  async enterRecoveryKey(recoveryKey: string): Promise<void> {
    const enteredRecoveryKey = recoveryKey.trim();
    try {
      await this.dependencies.inspectRecoveryKey(enteredRecoveryKey);
    } catch {
      throw new Error("That isn’t a valid recovery key.");
    }
    if (this.lifecycle.state === "inactive") {
      throw new Error("Turn on cloud sync to use a recovery key.");
    }
    this.startAttempt(this.lifecycle.activationOwner, this.lifecycle.session, {
      enteredRecoveryKey,
    });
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
      this.lifecycle.state !== "starting" ||
      this.lifecycle.generation !== generation
    ) {
      return;
    }
    this.lifecycle.stage = stage;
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
    {
      pollingApproval = false,
      enteredRecoveryKey,
    }: { pollingApproval?: boolean; enteredRecoveryKey?: string },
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
      let recoveryKey: string | null;
      if (enteredRecoveryKey) {
        this.setStartingStage(generation, "committing_enrollment");
        const identity =
          await this.dependencies.inspectRecoveryKey(enteredRecoveryKey);
        if (generation !== this.generation) return;
        lastUsedSession =
          this.activeSessionFor(accountUserId) ?? lastUsedSession;
        await this.storeAndClaimIdentity(
          lastUsedSession,
          enteredRecoveryKey,
          identity.keyId,
        );
        if (generation !== this.generation) return;
        recoveryKey = enteredRecoveryKey;
      } else {
        this.setStartingStage(generation, "reading_key");
        recoveryKey = await this.dependencies.readRecoveryKey(accountUserId);
        if (generation !== this.generation) return;
      }
      if (!recoveryKey) {
        const device = await this.dependencies.getDevice();
        if (generation !== this.generation) return;
        this.setStartingStage(generation, "enrolling");
        lastUsedSession =
          this.activeSessionFor(accountUserId) ?? lastUsedSession;
        const attempt = this.enrollmentAttempt;
        const enrollment = await this.dependencies.enrollDevice(
          lastUsedSession,
          device,
          attempt,
        );
        this.failingPolls.delete("mobile_sync_enrollment_poll");
        if (enrollment.status === "pending") {
          if (generation !== this.generation) return;
          this.waitForApproval(
            activationOwner,
            generation,
            this.activeSessionFor(accountUserId) ?? lastUsedSession,
            enrollment.verification,
          );
          return;
        }
        if (
          enrollment.status === "denied" ||
          enrollment.status === "interrupted"
        ) {
          if (generation !== this.generation) return;
          const phase =
            enrollment.status === "denied"
              ? "approval_denied"
              : "approval_interrupted";
          this.lifecycle = {
            state: "failed",
            activationOwner,
            generation,
            session: this.activeSessionFor(accountUserId) ?? lastUsedSession,
            phase,
          };
          this.update({ ...initialSnapshot, phase, accountUserId });
          return;
        }
        if (enrollment.status === "first_device") {
          if (generation !== this.generation) return;
          generatedIdentity = true;
          this.setStartingStage(generation, "committing_enrollment");
          if (this.snapshot.verification) {
            this.update({
              ...this.snapshot,
              phase: "starting",
              verification: null,
            });
          }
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
          // enrollment. A cancelled attempt never installs the key.
          const activeForAccount = this.activeSessionFor(accountUserId);
          if (!activeForAccount || attempt.cancelled) return;
          this.setStartingStage(generation, "committing_enrollment");
          if (generation === this.generation && this.snapshot.verification) {
            this.update({
              ...this.snapshot,
              verification: { ...this.snapshot.verification, finishing: true },
            });
          }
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
    } catch (error) {
      if (generation !== this.generation) return;
      const phase = errorPhase(error);
      const latestSession = this.activeSessionFor(accountUserId);
      const committing =
        this.lifecycle.state === "starting" &&
        this.lifecycle.stage === "committing_enrollment";
      if (
        pollingApproval &&
        phase === "error" &&
        !hasRecoveryKey &&
        !committing
      ) {
        this.reportPollFailure(error, "mobile_sync_enrollment_poll");
        this.waitForApproval(
          activationOwner,
          generation,
          latestSession ?? lastUsedSession,
          this.snapshot.verification,
        );
        return;
      }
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
        this.waitForApproval(
          activationOwner,
          generation,
          latestSession ?? lastUsedSession,
          null,
        );
        return;
      }
      if (!isExpectedOutcome(error)) {
        this.dependencies.reportError(error, "mobile_sync_start");
      }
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
      this.failingPolls.delete("mobile_sync_status");
      if (generation !== this.generation) return;
      this.applyStatus(status);
    } catch (error) {
      this.reportPollFailure(error, "mobile_sync_status");
    }
  }

  // Polls repeat every few seconds, so report only the first failure of a
  // streak; the next success ends it.
  private reportPollFailure(error: unknown, operation: string): void {
    if (this.failingPolls.has(operation)) return;
    this.failingPolls.add(operation);
    this.dependencies.reportError(error, operation);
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
        this.reportPollFailure(error, "mobile_sync_status");
        return;
      }
      this.failingPolls.delete("mobile_sync_status");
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
    }, this.pollIntervalMs);
  }

  private waitForApproval(
    activationOwner: number,
    generation: number,
    session: MobileSyncSession,
    verification: DeviceEnrollmentVerification | null,
  ): void {
    this.lifecycle = {
      state: "approval_pending",
      activationOwner,
      generation,
      session,
    };
    this.update({
      ...initialSnapshot,
      phase: "approval_pending",
      accountUserId: session.accountUserId,
      verification: verification && { ...verification, finishing: false },
    });
    if (this.approvalPollMs <= 0) return;
    this.retryTimer = this.timers.setTimeout(() => {
      if (
        generation === this.generation &&
        this.lifecycle.state === "approval_pending" &&
        this.lifecycle.activationOwner === activationOwner
      ) {
        this.startAttempt(activationOwner, this.lifecycle.session, {
          pollingApproval: true,
        });
      }
    }, this.approvalPollMs);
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
