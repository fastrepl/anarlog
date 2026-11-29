import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import { buildRepository, writeRepository } from "./update-apt-repository.mjs";
import {
  readExpectedRepository,
  verifyRepository,
} from "./verify-apt-repository.mjs";

async function fixture(t) {
  const directory = await mkdtemp(path.join(os.tmpdir(), "anarlog-live-apt-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const packages = Object.fromEntries(
    ["amd64", "arm64"].map((architecture) => [
      architecture,
      {
        control: `Package: anarlog\nVersion: 1.4.22\nArchitecture: ${architecture}\n`,
        hashes: {
          md5: "a".repeat(32),
          sha1: "a".repeat(40),
          sha256: "a".repeat(64),
        },
        size: 123,
      },
    ]),
  );
  await writeRepository(
    directory,
    buildRepository({
      version: "1.4.22",
      date: "2026-09-08T00:00:00Z",
      packages,
    }),
  );
  for (const file of [
    "anarlog-archive-keyring.asc",
    "dists/stable/InRelease",
    "dists/stable/Release.gpg",
  ]) {
    await writeFile(path.join(directory, file), `fixture ${file}`);
  }
  return directory;
}

test("verifies the key, signatures, and both architectures including compressed indexes", async (t) => {
  const files = await readExpectedRepository(await fixture(t), "1.4.22");
  const visited = [];
  await verifyRepository(files, async (url) => {
    assert.ok(url.startsWith("https://anarlog.so/apt/"));
    const file = url.slice("https://anarlog.so/apt/".length);
    visited.push(file);
    return new Response(files.get(file));
  });
  assert.equal(visited.length, 8);
  assert.ok(visited.includes("dists/stable/main/binary-arm64/Packages.gz"));
  assert.ok(visited.includes("dists/stable/main/binary-amd64/Packages.gz"));
});

test("rejects a checkout with the wrong release version before checking production", async (t) => {
  const directory = await fixture(t);
  await assert.rejects(
    readExpectedRepository(directory, "1.4.21"),
    /Expected APT metadata for 1.4.21/,
  );
  await assert.rejects(
    readExpectedRepository(directory, undefined),
    /must be a stable version/,
  );
});

test("rejects each stale or corrupted live file, even when the Release version matches", async (t) => {
  const files = await readExpectedRepository(await fixture(t), "1.4.22");
  for (const staleFile of files.keys()) {
    await assert.rejects(
      verifyRepository(files, async (url) => {
        const file = url.slice("https://anarlog.so/apt/".length);
        return new Response(file === staleFile ? "stale" : files.get(file));
      }),
      /Live APT file differs/,
    );
  }
});

test("rejects unsuccessful responses and network failures", async (t) => {
  const files = await readExpectedRepository(await fixture(t), "1.4.22");
  await assert.rejects(
    verifyRepository(
      files,
      async () => new Response("unavailable", { status: 503 }),
    ),
    /failed with 503/,
  );
  await assert.rejects(
    verifyRepository(files, async () => {
      throw new Error("network unavailable");
    }),
    /network unavailable/,
  );
});
