export const WINDOWS_BRIDGE_FEED =
  "https://cdn.crabnebula.app/update/fastrepl/anarlog/windows-x86_64-nsis/1.4.36?channel=stable";

const CDN_CACHE =
  "max-age=300, stale-while-revalidate=86400, stale-if-error=86400";

export function withRangedAsset<T extends { url?: unknown }>(manifest: T): T {
  if (typeof manifest.url !== "string") return manifest;
  const url = new URL(manifest.url);
  const id = /^\/asset\/([0-9A-Z]{26})$/.exec(url.pathname)?.[1];
  if (url.hostname !== "cdn.crabnebula.app" || !id) return manifest;
  return {
    ...manifest,
    url: `https://desktop.anarlog.so/update-asset/${id}${url.search}`,
  };
}

export async function windowsBridgeFeed(request = fetch) {
  const manifest = await request(WINDOWS_BRIDGE_FEED)
    .then((response) => (response.status === 200 ? response.json() : null))
    .catch(() => null);
  if (!manifest) {
    return new Response(null, {
      status: 204,
      headers: { "Cache-Control": "no-store" },
    });
  }
  return Response.json(withRangedAsset(manifest), {
    headers: {
      "Cache-Control": "no-store",
      "Vercel-CDN-Cache-Control": CDN_CACHE,
    },
  });
}
