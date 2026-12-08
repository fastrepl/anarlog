import assert from "node:assert/strict";
import test from "node:test";

import {
  WINDOWS_BRIDGE_FEED,
  windowsBridgeFeed,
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
    "max-age=300, stale-while-revalidate=3600, stale-if-error=86400",
  );
  assert.equal(
    (await response.json()).url,
    "https://desktop.anarlog.so/update-asset/01M9A2T7VSS0KEB4GGSKBS05QX",
  );
});

test("never caches an upstream error or a missing update", async () => {
  for (const [upstream, status] of [
    [429, 502],
    [500, 502],
    [204, 204],
  ]) {
    const response = await windowsBridgeFeed(
      async () => new Response(null, { status: upstream }),
    );
    assert.equal(response.status, status);
    assert.equal(response.headers.get("Cache-Control"), "no-store");
    assert.equal(response.headers.get("Vercel-CDN-Cache-Control"), null);
  }
});
