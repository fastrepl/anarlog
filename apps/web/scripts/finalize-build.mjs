import { traceNodeModules } from "nf3";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { cp, mkdir, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";

import { getCanonicalUrl, localeHubs } from "../src/lib/seo.ts";

const vercel =
  process.env.NITRO_PRESET === "vercel" || process.env.VERCEL === "1";
const publicDir = vercel ? ".vercel/output/static" : ".output/public";
const serverDir = vercel
  ? ".vercel/output/functions/__server.func"
  : ".output/server";
if (!existsSync(publicDir) || !existsSync(serverDir))
  throw new Error("Missing Nitro build output");

await traceNodeModules([createRequire(import.meta.url).resolve("sharp")], {
  rootDir: process.cwd(),
  outDir: serverDir,
  fullTraceInclude: ["sharp"],
  writePackageJson: true,
});

await cp("public/sitemap.xml", `${publicDir}/sitemap.xml`);
const localizedLinks = localeHubs
  .filter(
    ({ path }) => path !== "/" && existsSync(`${publicDir}${path}index.html`),
  )
  .map(({ name, path }) => `- [${name}](${getCanonicalUrl(path)})`);
if (localizedLinks.length) {
  for (const file of ["llms.txt", "llms-full.txt"]) {
    const source = await readFile(`public/${file}`, "utf8");
    await writeFile(
      `${publicDir}/${file}`,
      `${source.trimEnd()}\n\n## Localized Hubs\n\n${localizedLinks.join("\n")}\n`,
    );
  }
}
await mkdir(`${serverDir}/public`, { recursive: true });
await cp("public/fonts", `${serverDir}/public/fonts`, { recursive: true });
const result = spawnSync("pnpm", ["exec", "pagefind", "--site", publicDir], {
  stdio: "inherit",
});
if (result.error) throw result.error;
if (result.status !== 0) process.exit(result.status ?? 1);
