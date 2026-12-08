import type { Session } from "@supabase/supabase-js";

import type { AuthSessionMachine, AuthSessionState } from "./session-machine";

type AuthClient = {
  auth: {
    setSession: (credentials: {
      access_token: string;
      refresh_token: string;
    }) => Promise<{
      data: { session: Session | null };
      error: unknown;
    }>;
    signOut: (options: { scope: "local" }) => Promise<{ error: unknown }>;
    stopAutoRefresh: () => void;
  };
};

type AuthStorage = {
  removeItem: (key: string) => Promise<void>;
};

export class AuthSessionOperations {
  private storageQueue: Promise<void> = Promise.resolve();
  private pendingSignOut: Promise<void> | null = null;
  private readonly machine: AuthSessionMachine;
  private readonly client: AuthClient;
  private readonly storage: AuthStorage;
  private readonly storageKey: string;
  private readonly onStateChange: (state: AuthSessionState) => void;
  private readonly removeDeviceKeys: (
    accountUserId: string,
    options: { recovery: boolean },
  ) => Promise<void>;
  private readonly onSignOutStarted: () => void;
  private readonly onNeedsStartupRestore: () => void;
  private readonly onSetSessionError: (error: unknown) => void;
  private readonly onSignOutError: (error: unknown) => void;
  private readonly onStorageClearError: (error: unknown) => void;
  private readonly onDeviceKeyRemovalError: (error: unknown) => void;

  constructor(dependencies: {
    machine: AuthSessionMachine;
    client: AuthClient;
    storage: AuthStorage;
    storageKey: string;
    onStateChange: (state: AuthSessionState) => void;
    removeDeviceKeys: (
      accountUserId: string,
      options: { recovery: boolean },
    ) => Promise<void>;
    onSignOutStarted: () => void;
    onNeedsStartupRestore: () => void;
    onSetSessionError: (error: unknown) => void;
    onSignOutError: (error: unknown) => void;
    onStorageClearError: (error: unknown) => void;
    onDeviceKeyRemovalError: (error: unknown) => void;
  }) {
    this.machine = dependencies.machine;
    this.client = dependencies.client;
    this.storage = dependencies.storage;
    this.storageKey = dependencies.storageKey;
    this.onStateChange = dependencies.onStateChange;
    this.removeDeviceKeys = dependencies.removeDeviceKeys;
    this.onSignOutStarted = dependencies.onSignOutStarted;
    this.onNeedsStartupRestore = dependencies.onNeedsStartupRestore;
    this.onSetSessionError = dependencies.onSetSessionError;
    this.onSignOutError = dependencies.onSignOutError;
    this.onStorageClearError = dependencies.onStorageClearError;
    this.onDeviceKeyRemovalError = dependencies.onDeviceKeyRemovalError;
  }

  signOut({ removeRecoveryKey = false } = {}): Promise<void> {
    const accountUserId = this.machine.getState().session?.user.id;
    const signedOut = this.machine.beginSignOut();
    this.onStateChange(signedOut.state);
    this.onSignOutStarted();

    let task!: Promise<void>;
    task = this.enqueueStorageOperation(async () => {
      try {
        if (accountUserId) {
          await this.removeDeviceKeys(accountUserId, {
            recovery: removeRecoveryKey,
          }).catch((error: unknown) => {
            this.onDeviceKeyRemovalError(error);
          });
        }
        const { error } = await this.client.auth
          .signOut({ scope: "local" })
          .catch((error: unknown) => ({ error }));
        if (error) {
          this.onSignOutError(error);
          // auth-js can early-return without clearing storage; force local
          // cleanup so the session cannot silently resurrect on next launch.
          this.client.auth.stopAutoRefresh();
          await this.storage
            .removeItem(this.storageKey)
            .catch((storageError) => {
              this.onStorageClearError(storageError);
            });
        }
      } finally {
        if (this.pendingSignOut === task) {
          this.pendingSignOut = null;
        }
      }
    });
    this.pendingSignOut = task;
    return task;
  }

  signOutEpoch(): number {
    return this.machine.getSignOutEpoch();
  }

  async installDeepLinkSession(
    accessToken: string,
    refreshToken: string,
    signOutEpochAtStart = this.machine.getSignOutEpoch(),
  ): Promise<boolean> {
    if (this.machine.getSignOutEpoch() !== signOutEpochAtStart) {
      return false;
    }
    while (this.pendingSignOut) {
      await this.pendingSignOut;
      if (this.machine.getSignOutEpoch() !== signOutEpochAtStart) {
        return false;
      }
    }

    const capturedSignOutEpoch = this.machine.beginDeepLinkSignIn();
    return this.enqueueStorageOperation(async () => {
      if (!this.machine.canCommitDeepLinkSignIn(capturedSignOutEpoch)) {
        const cancelled = this.machine.finishDeepLinkSignIn(
          capturedSignOutEpoch,
          { ok: false },
        );
        if (cancelled.needsStartupRestore) this.onNeedsStartupRestore();
        return false;
      }

      try {
        const { data, error } = await this.client.auth.setSession({
          access_token: accessToken,
          refresh_token: refreshToken,
        });
        if (error) {
          this.onSetSessionError(error);
          const failed = this.machine.finishDeepLinkSignIn(
            capturedSignOutEpoch,
            { ok: false },
          );
          if (failed.needsStartupRestore) this.onNeedsStartupRestore();
          return false;
        }
        const committed = this.machine.finishDeepLinkSignIn(
          capturedSignOutEpoch,
          {
            ok: true,
            session: data.session ?? null,
          },
        );
        if (committed.applied) {
          this.onStateChange(committed.state);
        }
        return this.machine.canCommitDeepLinkSignIn(capturedSignOutEpoch);
      } catch (error) {
        this.onSetSessionError(error);
        const failed = this.machine.finishDeepLinkSignIn(capturedSignOutEpoch, {
          ok: false,
        });
        if (failed.needsStartupRestore) this.onNeedsStartupRestore();
        return false;
      }
    });
  }

  private enqueueStorageOperation<T>(operation: () => Promise<T>): Promise<T> {
    const result = this.storageQueue.then(operation, operation);
    this.storageQueue = result.then(
      () => undefined,
      () => undefined,
    );
    return result;
  }
}
