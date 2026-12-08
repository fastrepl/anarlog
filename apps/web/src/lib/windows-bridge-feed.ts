// Windows 1.4.36 can only save an update served as `206`; see desktopUpdateRoutes.
export const WINDOWS_BRIDGE_FEED =
  "https://cdn.crabnebula.app/update/fastrepl/anarlog/windows-x86_64-nsis/1.4.36?channel=stable";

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
