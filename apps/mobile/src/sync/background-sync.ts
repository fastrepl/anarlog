import { AppState } from "react-native";

import { requestMobileAttachmentUploads } from "@/attachment-sync/upload-runner";
import {
  countDueMobileAttachmentUploads,
  countFailedMobileAttachmentUploads,
} from "@/attachment-sync/upload-store";
import { captureOperationalError } from "@/lib/error-reporting";
import { nowIso } from "@/lib/ids";

import BackgroundSyncModule from "../../modules/background-sync";
import { backgroundSyncFailed, backgroundSyncWork } from "./background-work";
import type { MobileSyncSnapshot } from "./controller";
import { getMobileSyncSnapshot, syncMobileNow } from "./mobile-sync";

export type BackgroundSyncNativeModule = {
  setEnabled(enabled: boolean): Promise<void>;
  setPendingWork(remaining: number, synced: boolean): Promise<void>;
  finishBackgroundFlush(): Promise<void>;
  notifySyncFailed(): Promise<void>;
};

export type MobileBackgroundSyncDependencies = {
  native: BackgroundSyncNativeModule | null;
  appState: {
    addEventListener(
      type: "change",
      listener: (nextState: string) => void,
    ): { remove(): void };
  };
  countDueUploads: () => Promise<number>;
  countFailedUploads: (since?: string) => Promise<number>;
  getSyncSnapshot: () => MobileSyncSnapshot;
  requestUploads: () => void;
  syncNow: () => Promise<void>;
  nowIso: () => string;
  reportError: (error: unknown, operation: string) => void;
};

type ActiveBackgroundSyncState = {
  readonly phase: "active";
  readonly epoch: number;
  backgroundSince: string | null;
  flushing: boolean;
  notifiedFailure: boolean;
  lastReportedKey: string | null;
  updateSeq: number;
  lastAppliedUpdateSeq: number;
  appStateSubscription: { remove(): void };
};

type BackgroundSyncState =
  | { readonly phase: "disabled"; readonly epoch: number }
  | ActiveBackgroundSyncState;

export function createMobileBackgroundSyncCoordinator(
  dependencies: MobileBackgroundSyncDependencies,
): {
  activate: () => { refresh: () => void; stop: () => void };
} {
  let nextEpoch = 0;
  let state: BackgroundSyncState = { phase: "disabled", epoch: 0 };
  let operationQueue: Promise<void> = Promise.resolve();

  const activeFor = (epoch: number): ActiveBackgroundSyncState | null =>
    state.phase === "active" && state.epoch === epoch ? state : null;

  const enqueue = (
    action: string,
    work: () => Promise<void>,
  ): Promise<void> => {
    const run = async () => {
      try {
        await work();
      } catch (error) {
        dependencies.reportError(error, `background_sync_${action}`);
      }
    };
    operationQueue = operationQueue.then(run, run);
    return operationQueue;
  };

  const countFailedSafely = (since?: string) =>
    dependencies.countFailedUploads(since).catch((error: unknown) => {
      dependencies.reportError(error, "background_sync_count_failed_uploads");
      return null;
    });

  const update = async (epoch: number): Promise<void> => {
    const native = dependencies.native;
    const current = activeFor(epoch);
    if (!native || !current) return;

    const seq = ++current.updateSeq;
    const since = current.backgroundSince;
    let uploads: number;
    let failedUploads: number | null;
    let newFailedUploads: number | null;
    try {
      [uploads, failedUploads, newFailedUploads] = await Promise.all([
        dependencies.countDueUploads(),
        countFailedSafely(),
        since === null ? 0 : countFailedSafely(since),
      ]);
    } catch (error) {
      dependencies.reportError(error, "background_sync_refresh");
      return;
    }

    await enqueue("refresh", async () => {
      const active = activeFor(epoch);
      if (!active) return;
      if (seq < active.lastAppliedUpdateSeq) return;
      const snapshot = dependencies.getSyncSnapshot();
      const remaining = backgroundSyncWork(snapshot, uploads);
      const synced =
        remaining === 0 &&
        snapshot.hasUnsentChanges === false &&
        failedUploads === 0;
      if (
        since !== null &&
        since === active.backgroundSince &&
        !active.flushing &&
        !active.notifiedFailure &&
        backgroundSyncFailed(snapshot, newFailedUploads ?? 0)
      ) {
        active.notifiedFailure = true;
        try {
          await native.notifySyncFailed();
        } catch (error) {
          dependencies.reportError(error, "background_sync_notify_failure");
        }
      }
      active.lastAppliedUpdateSeq = seq;
      const key = `${remaining}:${synced}`;
      if (key === active.lastReportedKey) return;
      await native.setPendingWork(remaining, synced);
      const after = activeFor(epoch);
      if (after) {
        after.lastReportedKey = key;
      }
    });
  };

  const flush = async (epoch: number): Promise<void> => {
    const native = dependencies.native;
    const current = activeFor(epoch);
    if (!native || !current) return;

    current.backgroundSince = dependencies.nowIso();
    current.notifiedFailure = false;
    current.flushing = true;
    dependencies.requestUploads();
    try {
      await dependencies.syncNow();
    } catch (error) {
      dependencies.reportError(error, "background_sync_flush");
    } finally {
      const active = activeFor(epoch);
      if (active) {
        active.flushing = false;
        await update(epoch);
        await enqueue("flush", async () => {
          if (!activeFor(epoch)) return;
          await native.finishBackgroundFlush();
        });
      }
    }
  };

  return {
    activate() {
      const native = dependencies.native;
      if (!native) return { refresh: () => {}, stop: () => {} };

      if (state.phase === "active") {
        state.appStateSubscription.remove();
      }
      const epoch = ++nextEpoch;
      const appStateSubscription = dependencies.appState.addEventListener(
        "change",
        (nextState) => {
          const active = activeFor(epoch);
          if (!active) return;
          if (nextState === "background") {
            void flush(epoch);
          } else if (nextState === "active") {
            active.backgroundSince = null;
          }
        },
      );
      state = {
        phase: "active",
        epoch,
        backgroundSince: null,
        flushing: false,
        notifiedFailure: false,
        lastReportedKey: null,
        updateSeq: 0,
        lastAppliedUpdateSeq: 0,
        appStateSubscription,
      };

      void enqueue("enable", async () => {
        if (!activeFor(epoch)) return;
        await native.setEnabled(true);
      });

      const refresh = () => {
        if (activeFor(epoch)) {
          void update(epoch);
        }
      };

      const stop = () => {
        const active = activeFor(epoch);
        if (!active) return;
        active.appStateSubscription.remove();
        state = { phase: "disabled", epoch: ++nextEpoch };
        void enqueue("disable", async () => {
          await native.setEnabled(false);
        });
      };

      refresh();

      return { refresh, stop };
    },
  };
}

const defaultCoordinator = createMobileBackgroundSyncCoordinator({
  native: BackgroundSyncModule ?? null,
  appState: AppState,
  countDueUploads: countDueMobileAttachmentUploads,
  countFailedUploads: countFailedMobileAttachmentUploads,
  getSyncSnapshot: getMobileSyncSnapshot,
  requestUploads: requestMobileAttachmentUploads,
  syncNow: syncMobileNow,
  nowIso,
  reportError: (error, operation) => {
    captureOperationalError(error, { operation, level: "warning" });
  },
});

export function activateMobileBackgroundSync(): {
  refresh: () => void;
  stop: () => void;
} {
  return defaultCoordinator.activate();
}
