// Windows 1.4.36 can only save an update served as `206`; see desktopUpdateRoutes.
export const WINDOWS_BRIDGE_FEED =
  "https://cdn.crabnebula.app/update/fastrepl/anarlog/windows-x86_64-nsis/1.4.36?channel=stable";

// CrabNebula rate-limits Vercel's egress, so the CDN keeps the last good manifest and asks
// CrabNebula at most every few minutes. Only a manifest is cached; errors never are.
const CDN_CACHE =
  "max-age=300, stale-while-revalidate=3600, stale-if-error=86400";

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
  const response = await request(WINDOWS_BRIDGE_FEED);
  if (response.status !== 200) {
    return new Response(null, {
      status: response.status === 204 ? 204 : 502,
      headers: { "Cache-Control": "no-store" },
    });
  }
  return Response.json(withRangedAsset(await response.json()), {
    headers: {
      "Cache-Control": "no-store",
      "Vercel-CDN-Cache-Control": CDN_CACHE,
    },
  });
}
