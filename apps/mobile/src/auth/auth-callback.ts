export const pendingAuthStorageKey = "anarlog:auth:pending-handoff";
let callbackQueue: Promise<unknown> = Promise.resolve();

const CODE_VERIFIER_ALPHABET =
  "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

export type AuthCodeGrant = { code: string; codeVerifier: string };

export function codeVerifierFromBytes(bytes: Uint8Array) {
  return Array.from(bytes, (byte) => CODE_VERIFIER_ALPHABET[byte & 63]).join(
    "",
  );
}

export function base64ToBase64Url(value: string) {
  return value.replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export async function exchangeAuthCode({
  appUrl,
  grant,
  fetchImpl = fetch,
}: {
  appUrl: string;
  grant: AuthCodeGrant;
  fetchImpl?: typeof fetch;
}) {
  const response = await fetchImpl(
    `${appUrl.replace(/\/+$/, "")}/api/desktop-auth/token`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        code: grant.code,
        code_verifier: grant.codeVerifier,
      }),
    },
  );
  if (!response.ok) return null;
  const body: unknown = await response.json();
  if (
    typeof body !== "object" ||
    body === null ||
    !("access_token" in body) ||
    !("refresh_token" in body) ||
    typeof body.access_token !== "string" ||
    typeof body.refresh_token !== "string"
  )
    return null;
  return { accessToken: body.access_token, refreshToken: body.refresh_token };
}

async function checkAuthCallback({
  url,
  scheme,
  storage,
  now = Date.now(),
  installSession,
}: {
  url: string;
  scheme: string;
  storage: {
    getItem: (key: string) => Promise<string | null>;
    removeItem: (key: string) => Promise<void>;
  };
  now?: number;
  installSession?: (grant: AuthCodeGrant) => Promise<boolean>;
}) {
  try {
    const parsed = new URL(url);
    if (
      parsed.protocol !== `${scheme}:` ||
      parsed.hostname !== "auth" ||
      parsed.pathname !== "/callback"
    )
      return null;
    const code = parsed.searchParams.get("code");
    const state = parsed.searchParams.get("state");
    if (!code || !state) return null;
    const raw = await storage.getItem(pendingAuthStorageKey);
    if (!raw) return null;
    const pending = JSON.parse(raw);
    if (
      pending.state !== state ||
      typeof pending.codeVerifier !== "string" ||
      typeof pending.createdAt !== "number" ||
      now < pending.createdAt ||
      now - pending.createdAt > 15 * 60 * 1_000
    )
      return null;
    const grant = { code, codeVerifier: pending.codeVerifier };
    if (installSession && !(await installSession(grant))) return null;
    if ((await storage.getItem(pendingAuthStorageKey)) === raw)
      await storage.removeItem(pendingAuthStorageKey);
    return grant;
  } catch {
    return null;
  }
}

export function consumeAuthCallback(
  options: Parameters<typeof checkAuthCallback>[0],
) {
  const next = callbackQueue
    .catch(() => {})
    .then(() => checkAuthCallback(options));
  callbackQueue = next;
  return next;
}
