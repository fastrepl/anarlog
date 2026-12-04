import {
  createCipheriv,
  createDecipheriv,
  createHash,
  hkdfSync,
  randomBytes,
  timingSafeEqual,
} from "node:crypto";

const CODE_PATTERN = /^[A-Za-z0-9_-]{43}$/;
const CODE_VERIFIER_PATTERN = /^[A-Za-z0-9._~-]{43,128}$/;
const IV_BYTES = 12;
const TAG_BYTES = 16;

export type DesktopSessionTokens = {
  access_token: string;
  refresh_token: string;
};

export type DesktopAuthCodeStore = {
  issue: (row: {
    codeHash: Buffer;
    codeChallenge: string;
    sealedSession: Buffer;
  }) => Promise<void>;
  redeem: (
    codeHash: Buffer,
  ) => Promise<{ codeChallenge: string; sealedSession: Buffer } | null>;
};

// The session is sealed with a key derived from the code, which only the app receives, and is
// released only to a caller holding the PKCE verifier for the stored challenge.
export async function issueDesktopAuthCode(
  store: DesktopAuthCodeStore,
  tokens: DesktopSessionTokens,
  codeChallenge: string,
) {
  const code = randomBytes(32).toString("base64url");
  const iv = randomBytes(IV_BYTES);
  const cipher = createCipheriv("aes-256-gcm", sessionKey(code), iv);
  cipher.setAAD(Buffer.from(codeChallenge));
  const sealedSession = Buffer.concat([
    iv,
    cipher.update(
      JSON.stringify({
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
      }),
    ),
    cipher.final(),
    cipher.getAuthTag(),
  ]);
  await store.issue({ codeHash: hashCode(code), codeChallenge, sealedSession });
  return code;
}

export async function redeemDesktopAuthCode(
  store: DesktopAuthCodeStore,
  code: unknown,
  codeVerifier: unknown,
): Promise<DesktopSessionTokens | null> {
  if (
    typeof code !== "string" ||
    typeof codeVerifier !== "string" ||
    !CODE_PATTERN.test(code) ||
    !CODE_VERIFIER_PATTERN.test(codeVerifier)
  ) {
    return null;
  }

  const row = await store.redeem(hashCode(code));
  if (!row) return null;

  const expected = Buffer.from(row.codeChallenge);
  const actual = Buffer.from(pkceChallenge(codeVerifier));
  if (expected.length !== actual.length || !timingSafeEqual(expected, actual)) {
    return null;
  }

  try {
    const sealed = row.sealedSession;
    const decipher = createDecipheriv(
      "aes-256-gcm",
      sessionKey(code),
      sealed.subarray(0, IV_BYTES),
    );
    decipher.setAAD(expected);
    decipher.setAuthTag(sealed.subarray(sealed.length - TAG_BYTES));
    const session = JSON.parse(
      Buffer.concat([
        decipher.update(sealed.subarray(IV_BYTES, sealed.length - TAG_BYTES)),
        decipher.final(),
      ]).toString("utf8"),
    ) as Partial<DesktopSessionTokens>;
    if (
      typeof session.access_token !== "string" ||
      typeof session.refresh_token !== "string"
    ) {
      return null;
    }
    return {
      access_token: session.access_token,
      refresh_token: session.refresh_token,
    };
  } catch {
    return null;
  }
}

export function pkceChallenge(codeVerifier: string) {
  return createHash("sha256").update(codeVerifier).digest("base64url");
}

function hashCode(code: string) {
  return createHash("sha256").update(code).digest();
}

function sessionKey(code: string) {
  return Buffer.from(
    hkdfSync("sha256", code, Buffer.alloc(0), "anarlog desktop auth code", 32),
  );
}
