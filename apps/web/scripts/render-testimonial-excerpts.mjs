#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  testimonialExcerptWidths,
  testimonials,
} from "../src/components/home-page/testimonials.ts";

const XEET_REPO = "https://github.com/rauchg/xeet";
const XEET_COMMIT = "095ba15047fe5111bd93c64a726c027eb9794960";
const NOTO_BASE =
  "https://raw.githubusercontent.com/notofonts/notofonts.github.io/949d4047b178e37fe4d09647acaa064fb86bdbcc/fonts/NotoSans/unhinted/ttf";
const NOTO_FONTS = {
  "NotoSans-Regular.ttf":
    "f3961a9cde016d41a4879aecda1474d3a36d6bf54fa0e4643de029cc2248b0e8",
  "NotoSans-Bold.ttf":
    "87cb2d84472a7d66da659ee47b6cdb9552326e8c128245231f191b6ac72529d9",
};
const FONT_SCALE = 1.1;
const FRAME_INSET = 80;
const TEXT_X = 64;

const webDir = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const outDir = join(webDir, "public/images/testimonials");
const workDir = resolve(
  process.env.XEET_WORK_DIR ?? join(homedir(), ".cache/anarlog-xeet"),
);
const sourceDir = join(workDir, XEET_COMMIT);
const vendorDir = join(workDir, "open-vendor");
const xeetEnv = {
  ...Object.fromEntries(
    Object.entries(process.env).filter(([key]) => !key.startsWith("XEET_")),
  ),
  XEET_VENDOR_DIR: vendorDir,
};

const run = (cmd, args, options = {}) =>
  execFileSync(cmd, args, { stdio: "inherit", ...options });

async function prepareSource() {
  if (existsSync(join(sourceDir, "Cargo.toml"))) return;
  await mkdir(sourceDir, { recursive: true });
  run("git", ["init", "-q"], { cwd: sourceDir });
  run("git", ["fetch", "-q", "--depth", "1", XEET_REPO, XEET_COMMIT], {
    cwd: sourceDir,
  });
  run("git", ["checkout", "-q", "FETCH_HEAD"], { cwd: sourceDir });
}

async function prepareVendor() {
  await rm(vendorDir, { recursive: true, force: true });
  await mkdir(join(vendorDir, "fonts"), { recursive: true });
  for (const [file, sha256] of Object.entries(NOTO_FONTS)) {
    const response = await fetch(`${NOTO_BASE}/${file}`);
    if (!response.ok) throw new Error(`${file}: HTTP ${response.status}`);
    const bytes = Buffer.from(await response.arrayBuffer());
    const actual = createHash("sha256").update(bytes).digest("hex");
    if (actual !== sha256) throw new Error(`${file}: sha256 ${actual}`);
    await writeFile(join(vendorDir, "fonts", file), bytes);
  }
  const ranges = [
    [0, 591],
    [8192, 8303],
    [8364, 8364],
    [8482, 8482],
  ];
  const manifest = [400, 500, 700, 800].map((weight) => ({
    kind: "chirp",
    family: "TwitterChirp",
    weight,
    subset: "latin",
    file: weight < 700 ? "NotoSans-Regular.ttf" : "NotoSans-Bold.ttf",
    ranges,
  }));
  await writeFile(
    join(vendorDir, "fonts/manifest.json"),
    JSON.stringify(manifest),
  );
  await writeFile(join(vendorDir, "icons.json"), "{}");
  await writeFile(
    join(vendorDir, "tokens.json"),
    execFileSync("git", ["show", "HEAD:assets/vendor/tokens.json"], {
      cwd: sourceDir,
    }),
  );
  await rm(join(sourceDir, "assets/vendor"), { recursive: true, force: true });
}

function build() {
  run("cargo", ["build", "--release", "--locked", "-p", "xeet-cli"], {
    cwd: sourceDir,
    env: xeetEnv,
  });
  return join(sourceDir, "target/release/xeet");
}

async function renderExcerpt(xeet, testimonial, name, width) {
  const tmp = join(workDir, "tmp");
  await mkdir(tmp, { recursive: true });
  const post = join(tmp, "post.json");
  const svg = join(tmp, "post.svg");
  const geometry = join(tmp, "geometry.json");
  const report = join(tmp, "report.json");
  await writeFile(
    post,
    JSON.stringify({
      text: testimonial.excerpt,
      author: { name: testimonial.author, handle: testimonial.username },
      createdAt: testimonial.postedAt,
    }),
  );
  run(
    xeet,
    [
      "render",
      post,
      "--width",
      String(width + FRAME_INSET),
      "--font-scale",
      String(FONT_SCALE),
      "--svg",
      svg,
      "--geometry",
      geometry,
      "--report",
      report,
      "-o",
      join(tmp, "post.png"),
    ],
    { env: xeetEnv },
  );

  const { text } = JSON.parse(await readFile(report, "utf8"));
  if (text.visible !== testimonial.excerpt || text.truncated) {
    throw new Error(`${testimonial.username}: rendered text differs`);
  }

  const runs = JSON.parse(await readFile(geometry, "utf8")).items.filter(
    (item) => item.kind === "glyphs" && item.x === TEXT_X,
  );
  const [first, last] = [runs[1], runs.at(-1)];
  const top = Math.floor(first.y - first.size * 1.05);
  const height = Math.ceil(last.y + last.size * 0.35) - top;
  const source = await readFile(svg, "utf8");
  const cropped = source.replace(
    /^<svg [^>]*>/,
    `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox="${TEXT_X} ${top} ${width} ${height}">`,
  );
  await writeFile(join(outDir, `${testimonial.username}-${name}.svg`), cropped);
  return { name, width, height, lines: text.lines };
}

await prepareSource();
await prepareVendor();
const xeet = build();
await rm(outDir, { recursive: true, force: true });
await mkdir(outDir, { recursive: true });
for (const testimonial of testimonials) {
  for (const [name, width] of Object.entries(testimonialExcerptWidths)) {
    const result = await renderExcerpt(xeet, testimonial, name, width);
    console.log(testimonial.username, result);
  }
}
