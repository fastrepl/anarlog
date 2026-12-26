import { useSyncExternalStore } from "react";

import { iphoneDownload, isIphoneDownloadAvailable } from "@/lib/download";

function subscribe(onChange: () => void) {
  const interval = setInterval(onChange, 60_000);
  document.addEventListener("visibilitychange", onChange);
  window.addEventListener("pageshow", onChange);
  return () => {
    clearInterval(interval);
    document.removeEventListener("visibilitychange", onChange);
    window.removeEventListener("pageshow", onChange);
  };
}

export function useIphoneDownloadAvailable() {
  return useSyncExternalStore(
    subscribe,
    () => !iphoneDownload.paused && isIphoneDownloadAvailable(Date.now()),
    () => false,
  );
}
