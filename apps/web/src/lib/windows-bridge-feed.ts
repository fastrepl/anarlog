// Windows 1.4.36 can only save an update served as `206`; see desktopUpdateRoutes.
export const WINDOWS_BRIDGE_FEED =
  "https://cdn.crabnebula.app/update/fastrepl/anarlog/windows-x86_64-nsis/1.4.36?channel=stable";

// CrabNebula rate-limits Vercel's egress, so the CDN keeps the last good manifest and asks
// CrabNebula at most every few minutes. Only a manifest is cached. Without one, the feed
// answers "no update" uncached, and 1.4.36 checks again in 30 minutes instead of logging
// a failure; the long stale-while-revalidate keeps a cached manifest through failed refreshes.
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

export const WINDOWS_BRIDGE_PAUSED = true;

function noUpdate() {
  return new Response(null, {
    status: 204,
    headers: { "Cache-Control": "no-store" },
  });
}

export async function windowsBridgeFeed(request = fetch) {
  const manifest = await request(WINDOWS_BRIDGE_FEED)
    .then((response) => (response.status === 200 ? response.json() : null))
    .catch(() => null);
  if (!manifest) return noUpdate();
  return Response.json(withRangedAsset(manifest), {
    headers: {
      "Cache-Control": "no-store",
      "Vercel-CDN-Cache-Control": CDN_CACHE,
    },
  });
}

export async function windowsBridgeResponse(request = fetch) {
  if (WINDOWS_BRIDGE_PAUSED) return noUpdate();
  return windowsBridgeFeed(request);
}
