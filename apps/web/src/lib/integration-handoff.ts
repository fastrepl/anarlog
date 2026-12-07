// Older desktop builds put a Nango connect-session token in the URL fragment. The
// connect page mints its own session for the account signed in on the web and never
// reads it, so drop the fragment before history or telemetry can keep it.
export function prepareIntegrationRoutePrivacy() {
  if (typeof window === "undefined") return;
  if (!/session(?:_|%5f)token/i.test(window.location.hash)) return;

  window.history.replaceState(
    window.history.state,
    "",
    `${window.location.pathname}${window.location.search}`,
  );
}
