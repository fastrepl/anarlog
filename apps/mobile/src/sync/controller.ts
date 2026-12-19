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

type EnrollmentAttempt = DeviceEnrollmentAttempt & { cancelled: boolean };

type ActiveLifecycle = {
  readonly activationOwner: number;
  readonly generation: number;
  readonly session: MobileSyncSession;
  readonly attempt: EnrollmentAttempt;
};

type ControllerLifecycle =
  | { readonly state: "inactive"; readonly generation: number }
  | (ActiveLifecycle & {
      readonly state: "starting";
      readonly stage: StartingStage;
      readonly pendingTokenRefresh: boolean;
      readonly hasRecoveryKey: boolean;
    })
  | (ActiveLifecycle & {
      readonly state: "approval_pending";
      readonly stage: "waiting" | "polling" | "committing";
      readonly verification: DeviceEnrollmentVerification | null;
    })
  | (ActiveLifecycle & { readonly state: "ready" })
  | (ActiveLifecycle & {
      readonly state: "failed";
      readonly phase: FailedSyncPhase;
      readonly hasRecoveryKey: boolean;
      readonly errorMessage: string | null;
    });

type LifecycleEvent =
  | {
      type: "start";
      activationOwner: number;
      session: MobileSyncSession;
      attempt: EnrollmentAttempt;
      hasRecoveryKey: boolean;
    }
  | { type: "suspend" }
  | { type: "token"; session: MobileSyncSession }
  | { type: "poll" }
  | { type: "confirm"; code: string }
  | { type: "cancel" }
  | { type: "stage"; generation: number; stage: StartingStage }
  | { type: "commit"; generation: number; firstDevice: boolean }
  | {
      type: "approval";
      generation: number;
      verification: DeviceEnrollmentVerification | null;
    }
  | { type: "bootstrap"; generation: number }
  | { type: "ready"; generation: number }
  | {
      type: "fail";
      generation: number;
      phase: FailedSyncPhase;
      hasRecoveryKey?: boolean;
      errorMessage?: string;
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

function isExpectedOutcome(error: unknown): boolean {
  if (errorPhase(error) !== "error") return true;
  return (error as { code?: unknown } | null)?.code === "upgrade_required";
}

function errorMessage(error: unknown): string {
  return error instanceof Error
    ? error.message
    : "Cloud sync is temporarily unavailable.";
}

export function nextSyncLifecycle(
  state: ControllerLifecycle,
  event: LifecycleEvent,
): ControllerLifecycle {
  if ("generation" in event && event.generation !== state.generation) {
    return state;
  }
  if (event.type === "start") {
    return {
      state: "starting",
      activationOwner: event.activationOwner,
      generation: state.generation + 1,
      session: event.session,
      attempt: event.attempt,
      stage: "stopping_previous",
      pendingTokenRefresh: false,
      hasRecoveryKey: event.hasRecoveryKey,
    };
  }
  if (event.type === "suspend") {
    return { state: "inactive", generation: state.generation + 1 };
  }
  if (state.state === "inactive") return state;
  const { activationOwner, generation, session, attempt } = state;
  const active = { activationOwner, generation, session, attempt };
  switch (event.type) {
    case "token":
      return state.state === "starting" && state.stage === "bootstrapping"
        ? { ...state, session: event.session, pendingTokenRefresh: true }
        : { ...state, session: event.session };
    case "poll":
      return state.state === "approval_pending" && state.stage === "waiting"
        ? { ...state, generation: state.generation + 1, stage: "polling" }
        : state;
    case "confirm":
      return state.state === "approval_pending"
        ? { ...state, verification: { code: event.code, confirmed: true } }
        : state;
    case "cancel":
      return state.state === "approval_pending" && state.stage !== "committing"
        ? {
            ...active,
            generation: state.generation + 1,
            state: "failed",
            phase: "approval_cancelled",
            hasRecoveryKey: false,
            errorMessage: null,
          }
        : state;
    case "stage":
      return state.state === "starting"
        ? { ...state, stage: event.stage, pendingTokenRefresh: false }
        : state;
    case "commit":
      if (state.state === "starting") {
        return { ...state, stage: "committing_enrollment" };
      }
      if (state.state !== "approval_pending") return state;
      return event.firstDevice && state.verification
        ? {
            ...active,
            state: "starting",
            stage: "committing_enrollment",
            pendingTokenRefresh: false,
            hasRecoveryKey: false,
          }
        : { ...state, stage: "committing" };
    case "approval":
      return {
        ...active,
        state: "approval_pending",
        stage: "waiting",
        verification: event.verification,
      };
    case "bootstrap":
      return {
        ...active,
        state: "starting",
        stage: "bootstrapping",
        pendingTokenRefresh: false,
        hasRecoveryKey: true,
      };
    case "ready":
      return state.state === "starting" ? { ...active, state: "ready" } : state;
    case "fail":
      return {
        ...active,
        state: "failed",
        phase: event.phase,
        hasRecoveryKey:
          event.hasRecoveryKey ??
          snapshotOf(state, initialSnapshot).hasRecoveryKey,
        errorMessage: event.errorMessage ?? null,
      };
  }
}

function snapshotOf(
  state: ControllerLifecycle,
  previous: MobileSyncSnapshot,
): MobileSyncSnapshot {
  if (state.state === "inactive") {
    return {
      ...initialSnapshot,
      accountUserId: previous.accountUserId,
      hasRecoveryKey: previous.hasRecoveryKey,
    };
  }
  return {
    ...initialSnapshot,
    phase: state.state === "failed" ? state.phase : state.state,
    accountUserId: state.session.accountUserId,
    hasRecoveryKey:
      state.state === "ready" ||
      (state.state !== "approval_pending" && state.hasRecoveryKey),
    running: state.state === "ready",
    errorMessage: state.state === "failed" ? state.errorMessage : null,
    verification:
      state.state === "approval_pending" && state.verification
        ? { ...state.verification, finishing: state.stage === "committing" }
        : null,
  };
}

export class MobileSyncController {
  private snapshot = initialSnapshot;
  private activity: MobileSyncActivity[] = [];
  private readonly listeners = new Set<() => void>();
  private nextActivationOwner = 0;
  private lifecycle: ControllerLifecycle = { state: "inactive", generation: 0 };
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
    this.startAttempt(activationOwner, session, { freshAttempt: true });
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
    options: {
      pollingApproval?: boolean;
      enteredRecoveryKey?: string;
      freshAttempt?: boolean;
    } = {},
  ): void {
    const attempt: EnrollmentAttempt =
      options.freshAttempt || this.lifecycle.state === "inactive"
        ? { nonce: null, approval: null, cancelled: false }
        : this.lifecycle.attempt;
    const hasRecoveryKey =
      this.snapshot.accountUserId === session.accountUserId &&
      this.snapshot.hasRecoveryKey;
    const generation = this.generation + 1;
    this.clearTimers();
    this.activeSync = null;
    this.transition(
      options.pollingApproval
        ? { type: "poll" }
        : { type: "start", activationOwner, session, attempt, hasRecoveryKey },
    );
    this.enqueue(async () => {
      if (!options.pollingApproval) await this.stopSafely();
      await this.start(activationOwner, generation, session, attempt, options);
    });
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

    this.transition({ type: "token", session });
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
    this.clearTimers();
    this.activeSync = null;
    this.transition({ type: "suspend" });
    this.enqueue(async () => {
      await this.stopSafely();
    });
  }

  retry(): void {
    if (this.lifecycle.state !== "inactive") {
      this.startAttempt(
        this.lifecycle.activationOwner,
        this.lifecycle.session,
        {
          freshAttempt: true,
        },
      );
    }
  }

  confirmEnrollmentCode(code: string): void {
    const previous = this.lifecycle;
    if (previous.state !== "approval_pending") return;
    const approval = previous.attempt.approval;
    if (approval?.code !== code) return;
    approval.confirmed = true;
    this.transition({ type: "confirm", code });
    if (previous.stage === "waiting") {
      this.startAttempt(previous.activationOwner, previous.session, {
        pollingApproval: true,
      });
    }
  }

  cancelEnrollment(): void {
    const previous = this.lifecycle;
    this.transition({ type: "cancel" });
    if (previous === this.lifecycle || previous.state === "inactive") return;
    previous.attempt.cancelled = true;
    this.clearTimers();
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

  private get generation(): number {
    return this.lifecycle.generation;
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
      if (generation === this.generation && this.lifecycle.state === "ready") {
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
    attempt: EnrollmentAttempt,
    { enteredRecoveryKey }: { enteredRecoveryKey?: string },
  ): Promise<void> {
    if (generation !== this.generation) return;

    const accountUserId = initialSession.accountUserId;
    let lastUsedSession =
      this.activeSessionFor(accountUserId) ?? initialSession;
    let generatedIdentity = false;
    try {
      let recoveryKey: string | null;
      if (enteredRecoveryKey) {
        this.transition({ type: "commit", generation, firstDevice: false });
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
        this.transition({ type: "stage", generation, stage: "reading_key" });
        recoveryKey = await this.dependencies.readRecoveryKey(accountUserId);
        if (generation !== this.generation) return;
      }
      if (!recoveryKey) {
        const device = await this.dependencies.getDevice();
        if (generation !== this.generation) return;
        this.transition({ type: "stage", generation, stage: "enrolling" });
        lastUsedSession =
          this.activeSessionFor(accountUserId) ?? lastUsedSession;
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
            enrollment.verification,
          );
          return;
        }
        if (
          enrollment.status === "denied" ||
          enrollment.status === "interrupted"
        ) {
          this.transition({
            type: "fail",
            generation,
            phase:
              enrollment.status === "denied"
                ? "approval_denied"
                : "approval_interrupted",
            hasRecoveryKey: false,
          });
          return;
        }
        if (enrollment.status === "first_device") {
          if (generation !== this.generation) return;
          generatedIdentity = true;
          this.transition({ type: "commit", generation, firstDevice: true });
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
          const activeForAccount = this.activeSessionFor(accountUserId);
          if (!activeForAccount || attempt.cancelled) return;
          this.transition({ type: "commit", generation, firstDevice: false });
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
      }
      this.transition({ type: "bootstrap", generation });

      const device = await this.dependencies.getDevice();
      if (generation !== this.generation) return;

      let result: "configured" | "account_mismatch";
      for (;;) {
        this.transition({ type: "stage", generation, stage: "bootstrapping" });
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
        this.transition({
          type: "fail",
          generation,
          phase: "account_mismatch",
        });
        return;
      }

      this.transition({ type: "ready", generation });
      await this.refreshStatus(generation);
      if (generation !== this.generation) return;
      this.startPolling(generation);
    } catch (error) {
      if (generation !== this.generation) return;
      const phase = errorPhase(error);
      const latestSession = this.activeSessionFor(accountUserId);
      if (
        phase === "error" &&
        this.lifecycle.state === "approval_pending" &&
        this.lifecycle.stage === "polling"
      ) {
        this.reportPollFailure(error, "mobile_sync_enrollment_poll");
        this.waitForApproval(
          activationOwner,
          generation,
          this.lifecycle.verification,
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
        this.waitForApproval(activationOwner, generation, null);
        return;
      }
      if (!isExpectedOutcome(error)) {
        this.dependencies.reportError(error, "mobile_sync_start");
      }
      this.transition({
        type: "fail",
        generation,
        phase,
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
        this.transition({
          type: "fail",
          generation,
          phase: "account_mismatch",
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
      this.transition({
        type: "fail",
        generation,
        phase,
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

  private reportPollFailure(error: unknown, operation: string): void {
    if (this.failingPolls.has(operation)) return;
    this.failingPolls.add(operation);
    this.dependencies.reportError(error, operation);
  }

  private applyStatus(status: NativeSyncStatus): void {
    if (this.lifecycle.state !== "ready") return;
    this.update({
      ...this.snapshot,
      running: status.running,
      hasUnsentChanges: status.has_unsent_changes,
      lastSyncAtMs: status.last_sync_at_ms,
      errorMessage: status.last_error,
      consecutiveFailures: status.consecutive_failures,
    });
  }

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
    verification: DeviceEnrollmentVerification | null,
  ): void {
    this.transition({ type: "approval", generation, verification });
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

  private transition(event: LifecycleEvent): void {
    const previous = this.lifecycle;
    this.lifecycle = nextSyncLifecycle(previous, event);
    if (previous === this.lifecycle) return;
    if (["stage", "token", "poll"].includes(event.type)) return;
    this.update(snapshotOf(this.lifecycle, this.snapshot));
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
