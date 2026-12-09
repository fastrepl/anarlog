import { execFileSync } from "node:child_process";
import {
  appendFileSync,
  existsSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { readReleaseVersion } from "./release-version.mjs";

// Paths whose changes reach the desktop app users install, from desktop_ci.yaml's push filter.
export const DESKTOP_PATHS = [
  ".cargo/config.toml",
  "Cargo.lock",
  "Cargo.toml",
  "apps/cli",
  "apps/desktop-gpui",
  "browser-meeting-extension",
  "crates",
  "packages/design-system/src/tokens.css",
  "packages/utils",
  "tools/camera-watermark",
  "tools/meeting-capture",
];

export const TRAIN_AUTHOR = "github-actions[bot]";
const FEATURE_TYPES = new Set(["feat"]);
const FIX_TYPES = new Set(["fix", "perf", "revert"]);
const STAFF = new Set(["OWNER", "MEMBER", "COLLABORATOR"]);

export function parseStableTag(tag) {
  const match = /^desktop_v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(tag);
  return match ? match.slice(1).map(Number) : null;
}

function parseVersion(version) {
  return parseStableTag(`desktop_v${version}`);
}

export function compareVersions(a, b) {
  const [left, right] = [parseVersion(a), parseVersion(b)];
  for (let i = 0; i < 3; i += 1) {
    if (left[i] !== right[i]) return left[i] - right[i];
  }
  return 0;
}

function newest(tags) {
  return tags
    .filter((tag) => parseStableTag(tag))
    .map((tag) => tag.slice("desktop_v".length))
    .sort(compareVersions)
    .at(-1);
}

// The train ships what changed since the newest published release. Its version is the one main
// already prepares when that is ahead of every tag (a hand-prepared minor or a train that didn't
// publish), otherwise the next patch after the newest tag, since a tag whose publication failed
// can't be reused.
export function nextVersion(tags, published, prepared) {
  const latest = newest(tags);
  const released = newest(published);
  if (!latest || !released) {
    throw new Error(
      "No published desktop_v<major>.<minor>.<patch> release found",
    );
  }
  const [major, minor, patch] = parseVersion(latest);
  return {
    previousTag: `desktop_v${released}`,
    version:
      compareVersions(prepared, latest) > 0
        ? prepared
        : `${major}.${minor}.${patch + 1}`,
  };
}

// Conventional PR titles: feat is an improvement, fix/perf/revert a fix, every other type internal.
export function classify(subject) {
  const match = /^(\w+)(?:\([^)]*\))?(!)?:\s*(.+)$/.exec(subject.trim());
  if (!match) return null;
  const [, type, , rest] = match;
  const kind = FEATURE_TYPES.has(type)
    ? "improvement"
    : FIX_TYPES.has(type)
      ? "fix"
      : null;
  if (!kind) return null;
  const pr = /\s*\(#(\d+)\)$/.exec(rest);
  const text = (pr ? rest.slice(0, pr.index) : rest).trim().replace(/\.$/, "");
  return {
    kind,
    pr: pr ? Number(pr[1]) : null,
    text: text.charAt(0).toUpperCase() + text.slice(1),
  };
}

function count(n, one, many) {
  return `${n} ${n === 1 ? one : many}`;
}

export function renderNotes({ date, entries, repository }) {
  const improvements = entries.filter((entry) => entry.kind === "improvement");
  const fixes = entries.filter((entry) => entry.kind === "fix");
  const parts = [
    improvements.length &&
      count(improvements.length, "improvement", "improvements"),
    fixes.length && count(fixes.length, "fix", "fixes"),
  ].filter(Boolean);
  const line = (entry) => {
    const link = entry.pr
      ? ` ([#${entry.pr}](https://github.com/${repository}/pull/${entry.pr}))`
      : "";
    const thanks = entry.contributor
      ? ` Thanks [@${entry.contributor}](https://github.com/${entry.contributor}).`
      : "";
    return `- ${entry.text}${link}.${thanks}`;
  };
  const section = (title, items) =>
    items.length ? [`## ${title}`, "", ...items.map(line), ""] : [];
  return [
    "---",
    `date: "${date}"`,
    `summary: "This release brings ${parts.join(" and ")}."`,
    "---",
    "",
    ...section("Improvements", improvements),
    ...section("Fixes", fixes),
  ].join("\n");
}

function git(...args) {
  return execFileSync("git", args, { encoding: "utf8" }).trim();
}

function contributor(repository, pr) {
  if (!pr) return null;
  const author = JSON.parse(
    execFileSync(
      "gh",
      [
        "api",
        `repos/${repository}/pulls/${pr}`,
        "--jq",
        "{login: .user.login, type: .user.type, association: .author_association}",
      ],
      { encoding: "utf8" },
    ),
  );
  return author.type === "User" && !STAFF.has(author.association)
    ? author.login
    : null;
}

function output(values) {
  const lines = Object.entries(values).map(([key, value]) => `${key}=${value}`);
  if (process.env.GITHUB_OUTPUT)
    appendFileSync(process.env.GITHUB_OUTPUT, `${lines.join("\n")}\n`);
  console.log(lines.join("\n"));
}

function plan() {
  const repository = process.env.GITHUB_REPOSITORY ?? "fastrepl/anarlog";
  const tags = git("tag", "--list", "desktop_v*").split("\n").filter(Boolean);
  const published = execFileSync(
    "gh",
    [
      "release",
      "list",
      "--repo",
      repository,
      "--limit",
      "100",
      "--exclude-drafts",
      "--exclude-pre-releases",
      "--json",
      "tagName",
      "--jq",
      ".[].tagName",
    ],
    { encoding: "utf8" },
  )
    .split("\n")
    .filter(Boolean);
  const { previousTag, version } = nextVersion(
    tags,
    published,
    readReleaseVersion(),
  );
  const log = git(
    "log",
    "--no-merges",
    "--format=%s%x1f%an",
    `${previousTag}..HEAD`,
    "--",
    ...DESKTOP_PATHS,
  );
  const entries = log
    .split("\n")
    .filter(Boolean)
    .map((line) => line.split("\x1f"))
    .filter(([, author]) => author !== TRAIN_AUTHOR)
    .map(([subject]) => classify(subject))
    .filter(Boolean)
    .reverse();
  if (entries.length === 0) {
    output({
      skip: "true",
      reason: `no user-visible desktop change since ${previousTag}`,
      version,
      previous_tag: previousTag,
    });
    return;
  }

  const notes = join("packages/changelog/content/desktop", `${version}.md`);
  const handWritten =
    existsSync(notes) &&
    git("log", "-1", "--format=%an", "--", notes) !== TRAIN_AUTHOR;
  if (!handWritten) {
    for (const entry of entries)
      entry.contributor = contributor(repository, entry.pr);
    const date = new Date().toISOString().slice(0, 10);
    writeFileSync(notes, renderNotes({ date, entries, repository }));
  }
  output({
    skip: "false",
    reason: `${entries.length} user-visible desktop changes since ${previousTag}`,
    version,
    previous_tag: previousTag,
  });
}

if (
  process.argv[1] &&
  realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))
) {
  if (process.argv[2] === "plan") {
    plan();
  } else if (process.argv[2] === "paths") {
    console.log(DESKTOP_PATHS.join("\n"));
  } else {
    console.error("Usage: node scripts/desktop-release-train.mjs plan|paths");
    process.exitCode = 1;
  }
}
