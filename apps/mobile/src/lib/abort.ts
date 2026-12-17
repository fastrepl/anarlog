export function throwIfAborted(signal?: AbortSignal | null): void {
  if (!signal?.aborted) return;
  throw (
    signal.reason ??
    Object.assign(new Error("Operation cancelled."), { name: "AbortError" })
  );
}
