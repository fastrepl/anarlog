import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import test from "node:test";

test("server requests are not counted as Sentry sessions", async () => {
  const envelopes = [];
  const ingest = createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => {
      envelopes.push(body);
      res.end("{}");
    });
  });
  ingest.listen(0, "127.0.0.1");
  await once(ingest, "listening");

  process.env.SENTRY_DSN = `http://public@127.0.0.1:${ingest.address().port}/1`;
  process.env.SENTRY_ENVIRONMENT = "production";
  process.env.APP_VERSION = "0.0.0-session-test";
  const Sentry = await import("@sentry/tanstackstart-react");
  await import("./instrument.server.mjs");

  const app = createServer((_req, res) => res.end("ok"));
  app.listen(0, "127.0.0.1");
  await once(app, "listening");
  for (let i = 0; i < 3; i++) {
    const res = await fetch(`http://127.0.0.1:${app.address().port}/`);
    await res.text();
  }
  await new Promise((resolve) => setTimeout(resolve, 300));
  await Sentry.flush(2000);
  await Sentry.close(2000);

  app.close();
  ingest.close();

  const itemTypes = envelopes.flatMap((envelope) =>
    envelope
      .split("\n")
      .slice(1)
      .flatMap((line) => {
        try {
          return [JSON.parse(line).type];
        } catch {
          return [];
        }
      })
      .filter(Boolean),
  );
  assert.deepEqual(
    itemTypes.filter((type) => type === "session" || type === "sessions"),
    [],
  );
});
