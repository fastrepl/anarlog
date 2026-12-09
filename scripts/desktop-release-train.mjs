import { execFileSync } from "node:child_process";
import {
  appendFileSync,
  existsSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { desktopUsers, sentryToken } from "./desktop-release-watch.mjs";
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
  "scripts/repack-linux-appimage.mjs",
  "tools/camera-watermark",
  "tools/meeting-capture",
];

// The train releases on its own only once a release with the quiet updater, which installs updates
// at quit or launch instead of prompting for a restart, has rolled out, so a release every 12 hours
// interrupts no one. QUIET_UPDATER is that release's version; null holds the train until it ships.
// It has rolled out when, of the desktop users Sentry release health counted in the last 24 hours
// (at least ROLLOUT.minUsers), ROLLOUT.share ran it or a newer release.
export const QUIET_UPDATER = null;
export const ROLLOUT = { share: 0.8, minUsers: 50 };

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

// Each user counts once per release they ran that day, so an update that day counts against the
// share until the older release ages out of the window.
export function rollout(users, quietUpdater = QUIET_UPDATER, limits = ROLLOUT) {
  if (!quietUpdater) {
    return {
      open: false,
      reason: "QUIET_UPDATER names no release yet",
    };
  }
  const total = users.reduce((sum, release) => sum + release.users, 0);
  const updated = users
    .filter((release) => compareVersions(release.version, quietUpdater) >= 0)
    .reduce((sum, release) => sum + release.users, 0);
  const share = total ? updated / total : 0;
  const measured = `${Math.floor(share * 100)}% of ${total} desktop users in the last 24 hours ran ${quietUpdater} or newer`;
  if (total < limits.minUsers) {
    return {
      open: false,
      reason: `${measured}, fewer than the ${limits.minUsers} users the measure needs`,
    };
  }
  return share >= limits.share
    ? { open: true, reason: measured }
    : {
        open: false,
        reason: `${measured}, short of ${limits.share * 100}%`,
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

async function plan() {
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

  const gate = rollout(
    QUIET_UPDATER ? await desktopUsers(await sentryToken()) : [],
  );
  console.log(`Quiet updater rollout: ${gate.reason}`);
  if (!gate.open) {
    output({
      skip: "true",
      reason: `held until the quiet updater rolls out (${gate.reason})`,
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
    plan().catch((error) => {
      console.error(error.message);
      process.exitCode = 1;
    });
  } else if (process.argv[2] === "paths") {
    console.log(DESKTOP_PATHS.join("\n"));
  } else {
    console.error("Usage: node scripts/desktop-release-train.mjs plan|paths");
    process.exitCode = 1;
  }
}
