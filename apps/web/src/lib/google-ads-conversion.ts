import {
  googleAdsBlocked,
  googleAdsPageFields,
  whenGoogleAdsReady,
} from "./google-tag.ts";

export function reportDownloadConversion(
  gtag: ((...args: unknown[]) => void) | undefined,
  onComplete?: () => void,
) {
  let completed = false;
  let timeout: ReturnType<typeof setTimeout> | undefined;
  const finish = () => {
    if (completed) return;
    completed = true;
    clearTimeout(timeout);
    onComplete?.();
  };
  if (!gtag || googleAdsBlocked()) {
    finish();
    return;
  }
  if (onComplete) timeout = setTimeout(finish, 1000);
  const clickedAt = currentPage();
  whenGoogleAdsReady(() => {
    // A conversion that waited for Ads counts only on the page it was made on,
    // so a later click id can't take its credit.
    if (googleAdsBlocked() || currentPage() !== clickedAt) {
      finish();
      return;
    }
    try {
      gtag("event", "conversion", {
        send_to: "AW-18481972229/i7OTCMKHiJUdEIWI8uxE",
        ...googleAdsPageFields(),
        event_callback: finish,
        event_timeout: 1000,
      });
    } catch {
      finish();
    }
  });
}

function currentPage() {
  if (typeof window === "undefined") return undefined;
  return `${window.location.pathname}${window.location.search}`;
}
