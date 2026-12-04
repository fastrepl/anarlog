import { createServerFn, createServerOnlyFn } from "@tanstack/react-start";
import { z } from "zod";

import { desktopCodeChallengeSchema } from "@/functions/desktop-flow";
import {
  getSupabaseAdminClient,
  getSupabasePublicServerClient,
} from "@/functions/supabase";
import {
  type DesktopAuthCodeStore,
  issueDesktopAuthCode,
  redeemDesktopAuthCode,
} from "@/lib/desktop-auth-code";
import { captureOperationalError } from "@/lib/error-reporting";

const MAX_EXCHANGE_BODY_BYTES = 4096;
const NO_STORE_HEADERS = {
  "Cache-Control": "no-store",
  Pragma: "no-cache",
  "X-Content-Type-Options": "nosniff",
};

function supabaseDesktopAuthCodeStore(): DesktopAuthCodeStore {
  const admin = getSupabaseAdminClient();
  return {
    async issue({ codeHash, codeChallenge, sealedSession }) {
      const { error } = await admin.rpc("issue_desktop_auth_code", {
        p_code_hash: toBytea(codeHash),
        p_code_challenge: codeChallenge,
        p_sealed_session: toBytea(sealedSession),
      });
      if (error) {
        throw new Error("Desktop auth code could not be stored");
      }
    },
    async redeem(codeHash) {
      const { data, error } = await admin.rpc("redeem_desktop_auth_code", {
        p_code_hash: toBytea(codeHash),
      });
      const row: unknown = Array.isArray(data) ? data[0] : null;
      if (
        error ||
        typeof row !== "object" ||
        row === null ||
        !("code_challenge" in row) ||
        !("sealed_session" in row) ||
        typeof row.code_challenge !== "string" ||
        typeof row.sealed_session !== "string"
      ) {
        return null;
      }
      return {
        codeChallenge: row.code_challenge,
        sealedSession: fromBytea(row.sealed_session),
      };
    },
  };
}

export const createDesktopAuthCode = createServerFn({ method: "POST" })
  .validator(
    z.object({
      access_token: z.string().min(1).max(8192),
      refresh_token: z.string().min(1).max(1024),
      code_challenge: desktopCodeChallengeSchema,
    }),
  )
  .handler(async ({ data }) => {
    const { data: userData, error } =
      await getSupabasePublicServerClient().auth.getUser(data.access_token);
    if (error || !userData.user) {
      return null;
    }

    try {
      const code = await issueDesktopAuthCode(
        supabaseDesktopAuthCodeStore(),
        data,
        data.code_challenge,
      );
      return { code };
    } catch {
      captureOperationalError(new Error("Desktop auth code issue failed"), {
        operation: "desktop_auth_code_issue",
      });
      return null;
    }
  });

export const exchangeDesktopAuthCode = createServerOnlyFn(
  async (request: Request) => {
    const invalidGrant = () =>
      Response.json(
        { error: "invalid_grant" },
        { status: 400, headers: NO_STORE_HEADERS },
      );

    const contentLength = Number(request.headers.get("content-length") ?? NaN);
    if (
      !request.headers.get("content-type")?.startsWith("application/json") ||
      !(contentLength <= MAX_EXCHANGE_BODY_BYTES)
    ) {
      return invalidGrant();
    }

    let payload: unknown;
    try {
      const body = await request.text();
      if (body.length > MAX_EXCHANGE_BODY_BYTES) {
        return invalidGrant();
      }
      payload = JSON.parse(body);
    } catch {
      return invalidGrant();
    }
    if (typeof payload !== "object" || payload === null) {
      return invalidGrant();
    }

    const tokens = await redeemDesktopAuthCode(
      supabaseDesktopAuthCodeStore(),
      Reflect.get(payload, "code"),
      Reflect.get(payload, "code_verifier"),
    ).catch(() => {
      captureOperationalError(new Error("Desktop auth code exchange failed"), {
        operation: "desktop_auth_code_exchange",
      });
      return null;
    });

    return tokens
      ? Response.json(tokens, { headers: NO_STORE_HEADERS })
      : invalidGrant();
  },
);

function toBytea(value: Buffer) {
  return `\\x${value.toString("hex")}`;
}

function fromBytea(value: string) {
  return Buffer.from(value.replace(/^\\x/, ""), "hex");
}
