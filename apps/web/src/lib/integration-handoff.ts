export function prepareIntegrationRoutePrivacy() {
  if (typeof window === "undefined") return;
  if (!/session(?:_|%5f)token/i.test(window.location.hash)) return;

  window.history.replaceState(
    window.history.state,
    "",
    `${window.location.pathname}${window.location.search}`,
  );
}
