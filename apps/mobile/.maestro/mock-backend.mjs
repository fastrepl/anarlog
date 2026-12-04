import { createHash, createHmac, randomBytes, randomUUID } from "node:crypto";
import { createServer } from "node:http";

// Stands in for the web sign-in page and Supabase Auth so the flows can sign
// in as a free account without a real backend, account, or secret.
const port = Number(process.env.PORT ?? 8787);
const user = {
  id: "00000000-0000-4000-8000-00000000e2e1",
  aud: "authenticated",
  role: "authenticated",
  email: "e2e-free@example.com",
  app_metadata: { provider: "email", providers: ["email"] },
  user_metadata: {},
  created_at: "2026-01-01T00:00:00Z",
};

const challenges = new Map();

const encode = (value) =>
  Buffer.from(JSON.stringify(value)).toString("base64url");

function freeSession() {
  const now = Math.floor(Date.now() / 1000);
  const header = encode({ alg: "HS256", typ: "JWT" });
  const payload = encode({
    sub: user.id,
    email: user.email,
    aud: "authenticated",
    role: "authenticated",
    session_id: randomUUID(),
    iat: now,
    exp: now + 3600,
    entitlements: [],
    subscription_status: null,
  });
  const signature = createHmac("sha256", "e2e")
    .update(`${header}.${payload}`)
    .digest("base64url");
  return {
    access_token: `${header}.${payload}.${signature}`,
    token_type: "bearer",
    expires_in: 3600,
    expires_at: now + 3600,
    refresh_token: randomUUID(),
    user,
  };
}

function json(response, status, body) {
  response.writeHead(status, { "content-type": "application/json" });
  response.end(JSON.stringify(body));
}

createServer((request, response) => {
  const url = new URL(request.url ?? "/", "http://localhost");
  console.log(`${request.method} ${url.pathname}`);

  if (request.method === "GET" && url.pathname === "/auth") {
    const code = randomBytes(32).toString("base64url");
    challenges.set(code, url.searchParams.get("code_challenge"));
    const callback = new URL(
      `${url.searchParams.get("scheme")}://auth/callback`,
    );
    callback.searchParams.set("code", code);
    callback.searchParams.set(
      "state",
      url.searchParams.get("desktop_state") ?? "",
    );
    callback.searchParams.set(
      "method",
      url.searchParams.get("provider") ?? url.searchParams.get("view") ?? "",
    );
    response.writeHead(302, { location: callback.toString() });
    response.end();
    return;
  }
  if (request.method === "POST" && url.pathname === "/api/desktop-auth/token") {
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const { code, code_verifier } = JSON.parse(body);
      const challenge = challenges.get(code);
      challenges.delete(code);
      const verified =
        challenge &&
        createHash("sha256").update(code_verifier).digest("base64url") ===
          challenge;
      if (!verified) {
        json(response, 400, { error: "invalid_grant" });
        return;
      }
      const session = freeSession();
      json(response, 200, {
        access_token: session.access_token,
        refresh_token: session.refresh_token,
      });
    });
    return;
  }
  if (request.method === "GET" && url.pathname === "/auth/v1/user") {
    json(response, 200, user);
    return;
  }
  if (request.method === "POST" && url.pathname === "/auth/v1/token") {
    json(response, 200, freeSession());
    return;
  }
  if (request.method === "POST" && url.pathname === "/auth/v1/logout") {
    response.writeHead(204);
    response.end();
    return;
  }
  if (request.method === "GET" && url.pathname === "/rest/v1/workspaces") {
    json(response, 200, []);
    return;
  }
  json(response, 404, { message: "Not mocked" });
}).listen(port, () => {
  console.log(`Mock backend listening on ${port}`);
});
