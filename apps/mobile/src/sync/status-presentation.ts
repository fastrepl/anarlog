import type { MobileSyncPhase, MobileSyncSnapshot } from "./controller";

const phaseCopy: Record<
  MobileSyncPhase,
  { title: string; description: string }
> = {
  inactive: {
    title: "Cloud sync is off",
    description: "Sign in with Pro to sync.",
  },
  starting: {
    title: "Connecting…",
    description: "Setting up encrypted sync.",
  },
  approval_pending: {
    title: "Waiting for approval",
    description:
      "Approve this device from one that’s already syncing. Local notes stay safe.",
  },
  approval_denied: {
    title: "Request denied",
    description:
      "Your other device denied it. Try again or use your recovery key.",
  },
  approval_interrupted: {
    title: "Approval was interrupted",
    description: "The request changed before approval. Try again.",
  },
  approval_cancelled: {
    title: "Request cancelled",
    description: "Try again or use your recovery key.",
  },
  ready: {
    title: "Cloud sync is on",
    description: "End-to-end encrypted across your devices.",
  },
  error: {
    title: "Cloud sync needs attention",
    description: "Notes are safe on this device. Try again.",
  },
  device_limit: {
    title: "Device limit reached",
    description:
      "Pro includes 3 devices, Team 5 per member. Remove one to free a slot.",
  },
  identity_mismatch: {
    title: "Reconnect this device",
    description:
      "Remove this device in Device Management, then sign in here again.",
  },
  not_entitled: {
    title: "Anarlog Pro required",
    description: "Refresh your plan to keep syncing.",
  },
  reauth_required: {
    title: "Sign in again",
    description: "Your session expired.",
  },
  account_mismatch: {
    title: "Another account's notes are on this device",
    description:
      "Sync is blocked while they’re here. They stay hidden until that account signs in.",
  },
};

function relativeSyncTime(
  lastSyncAtMs: number | null,
  nowMs: number,
): string | null {
  if (!lastSyncAtMs) return null;
  const elapsedMinutes = Math.max(
    0,
    Math.floor((nowMs - lastSyncAtMs) / 60_000),
  );
  if (elapsedMinutes < 1) return "Last synced less than a minute ago";
  if (elapsedMinutes < 60) return `Last synced ${elapsedMinutes}m ago`;
  const elapsedHours = Math.floor(elapsedMinutes / 60);
  if (elapsedHours < 24) return `Last synced ${elapsedHours}h ago`;
  return `Last synced ${Math.floor(elapsedHours / 24)}d ago`;
}

export function syncStatusPresentation(
  snapshot: MobileSyncSnapshot,
  nowMs = Date.now(),
): {
  title: string;
  description: string;
  detail: string | null;
  healthy: boolean;
  pending: boolean;
  retrying: boolean;
} {
  const retrying =
    snapshot.phase === "ready" &&
    snapshot.running &&
    (snapshot.consecutiveFailures > 0 || snapshot.errorMessage !== null);
  const paused = snapshot.phase === "ready" && !snapshot.running;
  const awaitingFirstSync =
    snapshot.phase === "ready" &&
    snapshot.running &&
    snapshot.lastSyncAtMs === null &&
    !retrying;
  const copy = retrying
    ? {
        title: "Cloud sync is retrying",
        description:
          "Notes are safe on this device. Retrying in the background.",
      }
    : paused
      ? {
          title: "Cloud sync is paused",
          description: "Notes are safe on this device. Sync again when online.",
        }
      : awaitingFirstSync
        ? {
            title: "Finishing cloud sync",
            description: "Connected. Waiting for the first encrypted sync.",
          }
        : snapshot.phase === "ready" && snapshot.syncingNow
          ? {
              title: "Syncing…",
              description: "Sending and receiving changes.",
            }
          : snapshot.phase === "ready" && snapshot.hasUnsentChanges
            ? {
                title: "Changes waiting to sync",
                description: "Saved on this device.",
              }
            : snapshot.phase === "approval_pending" && snapshot.verification
              ? snapshot.verification.finishing
                ? {
                    title: "Finishing setup",
                    description: "Approved. Finishing setup.",
                  }
                : snapshot.verification.confirmed
                  ? {
                      title: "Finishing approval",
                      description: "Approve on your other device to finish.",
                    }
                  : {
                      title: "Confirm the code",
                      description:
                        "Continue only if your other device shows the same code.",
                    }
              : phaseCopy[snapshot.phase];

  const detail =
    snapshot.phase !== "ready"
      ? snapshot.errorMessage
      : snapshot.syncingNow
        ? "Syncing now…"
        : paused
          ? (snapshot.errorMessage ?? "Paused")
          : retrying
            ? (snapshot.errorMessage ?? "Retrying automatically")
            : snapshot.hasUnsentChanges
              ? "Changes waiting to sync"
              : awaitingFirstSync
                ? "Waiting for first sync"
                : relativeSyncTime(snapshot.lastSyncAtMs, nowMs);

  const pending =
    snapshot.phase === "approval_pending" ||
    (snapshot.phase === "ready" &&
      !retrying &&
      (snapshot.syncingNow ||
        snapshot.hasUnsentChanges === true ||
        awaitingFirstSync));

  return {
    ...copy,
    detail,
    healthy:
      snapshot.phase === "ready" &&
      snapshot.running &&
      snapshot.lastSyncAtMs !== null &&
      !retrying &&
      !pending,
    pending,
    retrying,
  };
}
