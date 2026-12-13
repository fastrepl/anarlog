type Stop = () => Promise<unknown>;
type Capture =
  | { kind: "reserved"; waiters: Array<(to: Capture | null) => void> }
  | { kind: "registered"; stop: Stop };
type Action = { type: "reserve" | "end" } | { type: "register"; stop: Stop };

const captures = new Map<string, Capture>();
const listeners = new Set<() => void>();

function transition(from: Capture | null, action: Action): Capture | null {
  switch (action.type) {
    case "reserve":
      if (from?.kind === "registered")
        console.warn("[capture] ignored reserve");
      return from ?? { kind: "reserved", waiters: [] };
    case "register":
      return { kind: "registered", stop: action.stop };
    case "end":
      return null;
  }
}

function apply(sessionId: string, action: Action): void {
  const from = captures.get(sessionId) ?? null;
  const to = transition(from, action);
  if (to === from) return;
  if (from?.kind === "reserved") from.waiters.forEach((resolve) => resolve(to));
  if (to?.kind !== from?.kind) captures.delete(sessionId);
  if (to) captures.set(sessionId, to);
  if (!from || !to) listeners.forEach((notify) => notify());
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
  return captures.size > 0;
}

export function isMobileSessionCaptureActive(sessionId: string): boolean {
  return captures.has(sessionId);
}

export async function stopMobileCapture(): Promise<boolean> {
  const entries = [...captures.values()];
  const reserved = entries.find((entry) => entry.kind === "reserved");
  const capture =
    entries.find((entry) => entry.kind === "registered") ??
    (await new Promise<Capture | null>((resolve) =>
      reserved ? reserved.waiters.push(resolve) : resolve(null),
    ));
  if (capture?.kind !== "registered") return false;
  await capture.stop();
  return true;
}
