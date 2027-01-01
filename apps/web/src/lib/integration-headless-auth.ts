const HEADLESS_OAUTH_INTEGRATION_IDS = new Set([
  "google-calendar",
  "google-contacts",
  "outlook",
  "linear",
  "github",
  "slack",
  "notion",
  "zoom",
  "fathom",
  "webex",
  "google-meet",
  "microsoft-teams",
]);

export function usesHeadlessOAuth(integrationId: string) {
  return HEADLESS_OAUTH_INTEGRATION_IDS.has(integrationId);
}

export function isConnectSessionFailed({
  isError,
  token,
}: {
  isError: boolean;
  token?: string;
}) {
  return isError && !token;
}

export function resolveConnectSessionRequest({
  action,
  connectionId,
  previousSession,
}: {
  action: "connect" | "reconnect";
  connectionId?: string;
  previousSession?: { mode?: string | null };
}): {
  mode: "connect" | "reconnect";
  connection_id?: string;
} {
  if (action !== "reconnect" || previousSession?.mode === "connect") {
    return { mode: "connect" };
  }
  return {
    mode: "reconnect",
    connection_id: connectionId,
  };
}
