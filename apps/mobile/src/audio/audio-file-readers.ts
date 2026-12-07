const activeReaders = new Map<string, number>();
const releaseListeners = new Set<
  (sessionId: string, filename: string) => void
>();

function readerKey(sessionId: string, filename: string): string {
  return `${sessionId}/${filename}`;
}

export function retainSessionAudioReader(
  sessionId: string,
  filename: string,
): () => void {
  if (!sessionId || !filename) return () => {};
  const key = readerKey(sessionId, filename);
  activeReaders.set(key, (activeReaders.get(key) ?? 0) + 1);
  let released = false;
  return () => {
    if (released) return;
    released = true;
    const next = (activeReaders.get(key) ?? 1) - 1;
    if (next <= 0) {
      activeReaders.delete(key);
      for (const listener of releaseListeners) {
        listener(sessionId, filename);
      }
    } else {
      activeReaders.set(key, next);
    }
  };
}

export function hasActiveSessionAudioReader(
  sessionId: string,
  filename: string,
): boolean {
  return (activeReaders.get(readerKey(sessionId, filename)) ?? 0) > 0;
}

export function onSessionAudioReaderReleased(
  listener: (sessionId: string, filename: string) => void,
): () => void {
  releaseListeners.add(listener);
  return () => {
    releaseListeners.delete(listener);
  };
}
