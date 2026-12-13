type Stop = () => Promise<unknown>;
type Capture =
  | {
      kind: "reserved";
      waiters: Array<(to: Capture | null) => void>;
      expiry?: ReturnType<typeof setTimeout>;
    }
  | { kind: "registered"; stop: Stop }
  | { kind: "stopped" };
type Action =
  | { type: "reserve" | "end" | "expire" }
  | { type: "register"; stop: Stop };

// A note that never mounts never registers or ends its reservation.
const STOP_WAIT_MS = 10_000;

const captures = new Map<string, Capture>();
const listeners = new Set<() => void>();

function transition(from: Capture | null, action: Action): Capture | null {
  switch (action.type) {
    case "reserve":
      if (from?.kind === "registered")
        console.warn("[capture] ignored reserve");
      return from && from.kind !== "stopped"
        ? from
        : { kind: "reserved", waiters: [] };
    case "register":
      return { kind: "registered", stop: action.stop };
    case "end":
      return null;
    case "expire":
      return from?.kind === "reserved" ? { kind: "stopped" } : from;
  }
}

function apply(sessionId: string, action: Action): void {
  const from = captures.get(sessionId) ?? null;
  const to = transition(from, action);
  if (to === from) return;
  if (from?.kind === "reserved") {
    clearTimeout(from.expiry);
    from.waiters.forEach((resolve) => resolve(to));
  }
  if (from?.kind === "stopped" && to?.kind === "registered")
    void Promise.resolve().then(to.stop);
  if (to?.kind !== from?.kind) captures.delete(sessionId);
  if (to) captures.set(sessionId, to);
  if (to?.kind !== from?.kind) listeners.forEach((notify) => notify());
}

export const reserveMobileCapture = (sessionId: string) =>
  apply(sessionId, { type: "reserve" });
export const registerMobileCapture = (sessionId: string, stop: Stop) =>
  apply(sessionId, { type: "register", stop });
export const endMobileCapture = (sessionId: string) =>
  apply(sessionId, { type: "end" });
export const beginMobileCapture = (sessionId: string, stop?: Stop) =>
  apply(sessionId, stop ? { type: "register", stop } : { type: "reserve" });

export function subscribeMobileCapture(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getMobileCaptureActive(): boolean {
  return [...captures.keys()].some(isMobileSessionCaptureActive);
}

export function isMobileSessionCaptureActive(sessionId: string): boolean {
  const kind = captures.get(sessionId)?.kind;
  return kind === "reserved" || kind === "registered";
}

export async function stopMobileCapture(): Promise<boolean> {
  const entries = [...captures];
  const [id, reserved] =
    entries.find(([, entry]) => entry.kind === "reserved") ?? [];
  const capture =
    entries.find(([, entry]) => entry.kind === "registered")?.[1] ??
    (await new Promise<Capture | null>((resolve) => {
      if (!id || reserved?.kind !== "reserved") return resolve(null);
      reserved.waiters.push(resolve);
      reserved.expiry ??= setTimeout(
        () => apply(id, { type: "expire" }),
        STOP_WAIT_MS,
      );
    }));
  if (capture?.kind !== "registered") return false;
  await capture.stop();
  return true;
}
