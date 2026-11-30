import type { AuthChangeEvent, Session } from "@supabase/supabase-js";

export type AuthSessionSource =
  | "startup"
  | "persisted_fallback"
  | "auth_event"
  | "deep_link"
  | "token_refresh";

export type AuthSignOutReason = "initial" | "fatal_error" | "signed_out";

export type AuthSessionState =
  | {
      readonly status: "loading";
      readonly session: null;
      readonly epoch: number;
    }
  | {
      readonly status: "signed_in";
      readonly session: Session;
      readonly epoch: number;
      readonly source: AuthSessionSource;
    }
  | {
      readonly status: "signed_out";
      readonly session: null;
      readonly epoch: number;
      readonly reason: AuthSignOutReason;
    };

export type StartupRestoreOutcome =
  | { readonly kind: "resolved"; readonly session: Session | null }
  | { readonly kind: "persisted_fallback"; readonly session: Session | null }
  | { readonly kind: "fatal_error" };

export type DeepLinkSignInResult =
  | { readonly ok: true; readonly session: Session | null }
  | { readonly ok: false };

export type TokenRefreshGuard = {
  readonly accountId: string;
  readonly signOutEpoch: number;
};

export class AuthSessionMachine {
  private state: AuthSessionState = {
    status: "loading",
    session: null,
    epoch: 0,
  };
  private nextEpoch = 0;
  private signOutEpoch = 0;
  private pendingSignOutEvents = 0;
  private startupRestoreEpoch: number | null = null;
  private inFlightDeepLinkEpochs: number[] = [];
  private startupRestoreSuppressedBySignIn = false;

  getState(): AuthSessionState {
    return this.state;
  }

  getSignOutEpoch(): number {
    return this.signOutEpoch;
  }

  beginStartupRestore(): number {
    this.startupRestoreEpoch = this.state.epoch;
    this.startupRestoreSuppressedBySignIn = false;
    return this.state.epoch;
  }

  canApplyStartupRestore(startupEpoch: number): boolean {
    return (
      this.state.status === "loading" &&
      this.state.epoch === startupEpoch &&
      this.inFlightDeepLinkEpochs.length === 0
    );
  }

  commitStartupRestore(
    startupEpoch: number,
    outcome: StartupRestoreOutcome,
  ): { applied: boolean; state: AuthSessionState } {
    this.finishStartupRestoreTracking(startupEpoch);
    if (!this.canApplyStartupRestore(startupEpoch)) {
      return { applied: false, state: this.state };
    }

    const epoch = ++this.nextEpoch;
    if (outcome.kind === "fatal_error") {
      this.state = {
        status: "signed_out",
        session: null,
        epoch,
        reason: "fatal_error",
      };
      return { applied: true, state: this.state };
    }

    if (outcome.session) {
      this.pendingSignOutEvents = 0;
      this.state = {
        status: "signed_in",
        session: outcome.session,
        epoch,
        source:
          outcome.kind === "persisted_fallback"
            ? "persisted_fallback"
            : "startup",
      };
    } else {
      this.state = {
        status: "signed_out",
        session: null,
        epoch,
        reason: "initial",
      };
    }
    return { applied: true, state: this.state };
  }

  discardSuppressedStartupRestore(startupEpoch: number): void {
    this.finishStartupRestoreTracking(startupEpoch);
  }

  beginDeepLinkSignIn(): number {
    const capturedSignOutEpoch = this.signOutEpoch;
    this.inFlightDeepLinkEpochs.push(capturedSignOutEpoch);
    return capturedSignOutEpoch;
  }

  canCommitDeepLinkSignIn(capturedSignOutEpoch: number): boolean {
    return this.signOutEpoch === capturedSignOutEpoch;
  }

  finishDeepLinkSignIn(
    capturedSignOutEpoch: number,
    result: DeepLinkSignInResult,
  ): {
    applied: boolean;
    needsStartupRestore: boolean;
    state: AuthSessionState;
  } {
    const index = this.inFlightDeepLinkEpochs.indexOf(capturedSignOutEpoch);
    if (index !== -1) {
      this.inFlightDeepLinkEpochs.splice(index, 1);
    }
    if (!result.ok) {
      const needsStartupRestore =
        this.inFlightDeepLinkEpochs.length === 0 &&
        this.startupRestoreSuppressedBySignIn &&
        this.state.status === "loading";
      if (needsStartupRestore) {
        this.startupRestoreSuppressedBySignIn = false;
      }
      return {
        applied: false,
        needsStartupRestore,
        state: this.state,
      };
    }

    if (this.signOutEpoch !== capturedSignOutEpoch) {
      return {
        applied: false,
        needsStartupRestore: false,
        state: this.state,
      };
    }

    this.startupRestoreSuppressedBySignIn = false;
    if (!result.session) {
      return {
        applied: false,
        needsStartupRestore: false,
        state: this.state,
      };
    }

    this.pendingSignOutEvents = 0;
    if (
      this.state.status === "signed_in" &&
      this.state.session.user.id === result.session.user.id &&
      this.state.session.access_token === result.session.access_token
    ) {
      return {
        applied: false,
        needsStartupRestore: false,
        state: this.state,
      };
    }

    const epoch = ++this.nextEpoch;
    this.state = {
      status: "signed_in",
      session: result.session,
      epoch,
      source: "deep_link",
    };
    return {
      applied: true,
      needsStartupRestore: false,
      state: this.state,
    };
  }

  beginSignOut(): { epoch: number; state: AuthSessionState } {
    const epoch = ++this.nextEpoch;
    this.signOutEpoch += 1;
    this.pendingSignOutEvents += 1;
    this.startupRestoreEpoch = null;
    this.startupRestoreSuppressedBySignIn = false;
    this.state = {
      status: "signed_out",
      session: null,
      epoch,
      reason: "signed_out",
    };
    return { epoch, state: this.state };
  }

  applyAuthStateChange(
    event: AuthChangeEvent,
    nextSession: Session | null,
  ): { applied: boolean; state: AuthSessionState } {
    switch (event) {
      case "INITIAL_SESSION": {
        if (nextSession) {
          if (
            this.state.status !== "loading" ||
            this.inFlightDeepLinkEpochs.length > 0
          ) {
            return { applied: false, state: this.state };
          }
          const epoch = ++this.nextEpoch;
          this.startupRestoreEpoch = null;
          this.pendingSignOutEvents = 0;
          this.state = {
            status: "signed_in",
            session: nextSession,
            epoch,
            source: "auth_event",
          };
          return { applied: true, state: this.state };
        }
        // INITIAL_SESSION(null) can race an offline persisted fallback or
        // deep-link sign-in; never clobber an active restore or resolved state.
        if (
          this.state.status !== "loading" ||
          this.startupRestoreEpoch !== null ||
          this.inFlightDeepLinkEpochs.length > 0
        ) {
          return { applied: false, state: this.state };
        }
        const epoch = ++this.nextEpoch;
        this.state = {
          status: "signed_out",
          session: null,
          epoch,
          reason: "initial",
        };
        return { applied: true, state: this.state };
      }

      case "SIGNED_IN": {
        if (!nextSession) {
          return { applied: false, state: this.state };
        }
        if (
          this.inFlightDeepLinkEpochs.length > 0 &&
          !this.hasActiveDeepLinkForCurrentEpoch()
        ) {
          return { applied: false, state: this.state };
        }
        const epoch = ++this.nextEpoch;
        this.startupRestoreEpoch = null;
        this.startupRestoreSuppressedBySignIn = false;
        this.pendingSignOutEvents = 0;
        this.state = {
          status: "signed_in",
          session: nextSession,
          epoch,
          source: "auth_event",
        };
        return { applied: true, state: this.state };
      }

      case "SIGNED_OUT": {
        // beginSignOut already advanced signOutEpoch and transitioned to
        // signed_out; consume its matching SDK callback without invalidating a
        // handoff that started after beginSignOut.
        if (
          this.state.status === "signed_out" &&
          this.pendingSignOutEvents > 0
        ) {
          this.pendingSignOutEvents -= 1;
          return { applied: false, state: this.state };
        }
        const epoch = ++this.nextEpoch;
        this.signOutEpoch += 1;
        this.pendingSignOutEvents = 0;
        this.startupRestoreEpoch = null;
        this.startupRestoreSuppressedBySignIn = false;
        this.state = {
          status: "signed_out",
          session: null,
          epoch,
          reason: "signed_out",
        };
        return { applied: true, state: this.state };
      }

      case "TOKEN_REFRESHED": {
        if (!nextSession) {
          return { applied: false, state: this.state };
        }
        if (this.state.status === "signed_out") {
          // setSession refreshes expired handoff tokens via TOKEN_REFRESHED
          // instead of SIGNED_IN; accept it only while a current-epoch handoff
          // is in flight.
          if (!this.hasActiveDeepLinkForCurrentEpoch()) {
            return { applied: false, state: this.state };
          }
          const epoch = ++this.nextEpoch;
          this.startupRestoreEpoch = null;
          this.startupRestoreSuppressedBySignIn = false;
          this.pendingSignOutEvents = 0;
          this.state = {
            status: "signed_in",
            session: nextSession,
            epoch,
            source: "auth_event",
          };
          return { applied: true, state: this.state };
        }
        if (
          this.state.status === "signed_in" &&
          this.state.session.user.id !== nextSession.user.id
        ) {
          return { applied: false, state: this.state };
        }
        const epoch = ++this.nextEpoch;
        this.startupRestoreEpoch = null;
        this.pendingSignOutEvents = 0;
        this.state = {
          status: "signed_in",
          session: nextSession,
          epoch,
          source: "auth_event",
        };
        return { applied: true, state: this.state };
      }

      default: {
        // USER_UPDATED, etc. must never resurrect a signed-out session or
        // overwrite a different signed-in account.
        if (!nextSession || this.state.status === "signed_out") {
          return { applied: false, state: this.state };
        }
        if (
          this.state.status === "signed_in" &&
          this.state.session.user.id !== nextSession.user.id
        ) {
          return { applied: false, state: this.state };
        }
        const epoch = ++this.nextEpoch;
        this.startupRestoreEpoch = null;
        this.pendingSignOutEvents = 0;
        this.state = {
          status: "signed_in",
          session: nextSession,
          epoch,
          source: "auth_event",
        };
        return { applied: true, state: this.state };
      }
    }
  }

  captureRefreshGuard(): TokenRefreshGuard | null {
    if (this.state.status !== "signed_in") return null;
    return {
      accountId: this.state.session.user.id,
      signOutEpoch: this.signOutEpoch,
    };
  }

  commitTokenRefresh(
    guard: TokenRefreshGuard,
    nextSession: Session | null,
  ): { applied: boolean; state: AuthSessionState } {
    if (
      !nextSession ||
      this.state.status !== "signed_in" ||
      this.signOutEpoch !== guard.signOutEpoch ||
      this.state.session.user.id !== guard.accountId ||
      nextSession.user.id !== guard.accountId
    ) {
      return { applied: false, state: this.state };
    }
    const epoch = ++this.nextEpoch;
    this.state = {
      status: "signed_in",
      session: nextSession,
      epoch,
      source: "token_refresh",
    };
    return { applied: true, state: this.state };
  }

  private hasActiveDeepLinkForCurrentEpoch(): boolean {
    return this.inFlightDeepLinkEpochs.includes(this.signOutEpoch);
  }

  private finishStartupRestoreTracking(startupEpoch: number): void {
    if (this.startupRestoreEpoch === startupEpoch) {
      this.startupRestoreEpoch = null;
    }
    if (
      this.state.status === "loading" &&
      this.state.epoch === startupEpoch &&
      this.inFlightDeepLinkEpochs.length > 0
    ) {
      this.startupRestoreSuppressedBySignIn = true;
    }
  }
}
