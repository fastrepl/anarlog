import assert from "node:assert/strict";
import test from "node:test";

import {
  WINDOWS_BRIDGE_FEED,
  windowsBridgeFeed,
  windowsBridgeResponse,
  withRangedAsset,
} from "./windows-bridge-feed.ts";

test("points the installer at the ranged asset route and keeps the query", () => {
  const manifest = {
    version: "2.0.10",
    signature: "sig",
    url: "https://cdn.crabnebula.app/asset/01M9A2T7VSS0KEB4GGSKBS05QX?from=%7B%22current%22%3A%221.4.36%22%7D",
  };
  assert.deepEqual(withRangedAsset(manifest), {
    ...manifest,
    url: "https://desktop.anarlog.so/update-asset/01M9A2T7VSS0KEB4GGSKBS05QX?from=%7B%22current%22%3A%221.4.36%22%7D",
  });
});

test("leaves manifests without a CrabNebula asset unchanged", () => {
  for (const manifest of [
    { version: "2.0.10" },
    {
      version: "2.0.10",
      url: "https://example.com/asset/01M9A2T7VSS0KEB4GGSKBS05QX",
    },
    {
      version: "2.0.10",
      url: "https://cdn.crabnebula.app/download/fastrepl/anarlog/latest",
    },
  ]) {
    assert.equal(withRangedAsset(manifest), manifest);
  }
});

test("lets the CDN cache only a successful manifest", async () => {
  const asset = "https://cdn.crabnebula.app/asset/01M9A2T7VSS0KEB4GGSKBS05QX";
  const requested: string[] = [];
  const response = await windowsBridgeFeed(async (url) => {
    requested.push(String(url));
    return Response.json({ version: "2.0.10", url: asset });
  });
  assert.deepEqual(requested, [WINDOWS_BRIDGE_FEED]);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("Cache-Control"), "no-store");
  assert.equal(
    response.headers.get("Vercel-CDN-Cache-Control"),
    "max-age=300, stale-while-revalidate=86400, stale-if-error=86400",
  );
  assert.equal(
    (await response.json()).url,
    "https://desktop.anarlog.so/update-asset/01M9A2T7VSS0KEB4GGSKBS05QX",
  );
});

test("answers an upstream failure with an uncached no-update", async () => {
  const upstreams: Array<() => Promise<Response>> = [
    async () => new Response(null, { status: 429 }),
    async () => new Response(null, { status: 500 }),
    async () => new Response(null, { status: 204 }),
    async () => new Response("<html>", { status: 200 }),
    async () => {
      throw new TypeError("fetch failed");
    },
  ];
  for (const upstream of upstreams) {
    const response = await windowsBridgeFeed(upstream);
    assert.equal(response.status, 204);
    assert.equal(response.headers.get("Cache-Control"), "no-store");
    assert.equal(response.headers.get("Vercel-CDN-Cache-Control"), null);
  }
});

test("answers an uncached no-update while paused, even with a manifest upstream", async () => {
  let requested = false;
  const response = await windowsBridgeResponse(async () => {
    requested = true;
    return Response.json({
      version: "2.0.11",
      url: "https://cdn.crabnebula.app/asset/01M9A2T7VSS0KEB4GGSKBS05QX",
    });
  });
  assert.equal(requested, false);
  assert.equal(response.status, 204);
  assert.equal(response.headers.get("Cache-Control"), "no-store");
  assert.equal(response.headers.get("Vercel-CDN-Cache-Control"), null);
});
