import { useSyncExternalStore } from "react";

import { iphoneDownload, isIphoneDownloadAvailable } from "@/lib/download";

const maxTimeoutMs = 2 ** 31 - 1;

function subscribe(onChange: () => void) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const schedule = () => {
    const remaining = Date.parse(iphoneDownload.availableUntil) - Date.now();
    if (remaining <= 0) return;
    timer = setTimeout(
      () => {
        onChange();
        schedule();
      },
      Math.min(remaining, maxTimeoutMs),
    );
  };

  schedule();
  document.addEventListener("visibilitychange", onChange);
  return () => {
    clearTimeout(timer);
    document.removeEventListener("visibilitychange", onChange);
  };
}

export function useIphoneDownloadAvailable() {
  return useSyncExternalStore(
    subscribe,
    () => isIphoneDownloadAvailable(Date.now()),
    () => false,
  );
}
