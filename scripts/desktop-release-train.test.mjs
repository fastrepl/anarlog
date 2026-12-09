import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import test from "node:test";

import {
  DESKTOP_PATHS,
  QUIET_UPDATER,
  classify,
  nextVersion,
  renderNotes,
  rollout,
} from "./desktop-release-train.mjs";

test("the train releases the next patch after the newest stable desktop tag", () => {
  const tags = [
    "desktop_v2.0.9",
    "desktop_v2.0.12",
    "desktop_v2.0.11",
    "desktop_v1.4.36",
    "desktop_v2.0.12-rc.3",
    "desktop_v2.0.13-dev.4",
  ];
  assert.deepEqual(nextVersion(tags, tags, "2.0.12"), {
    previousTag: "desktop_v2.0.12",
    version: "2.0.13",
  });
  assert.deepEqual(nextVersion(tags, tags, "2.0.3"), {
    previousTag: "desktop_v2.0.12",
    version: "2.0.13",
  });
});

test("a tag whose publication failed is skipped but its changes still ship", () => {
  const tags = ["desktop_v2.0.12", "desktop_v2.0.13"];
  assert.deepEqual(nextVersion(tags, ["desktop_v2.0.12"], "2.0.13"), {
    previousTag: "desktop_v2.0.12",
    version: "2.0.14",
  });
});

test("a version main already prepares past the newest tag is kept", () => {
  const tags = ["desktop_v2.0.12"];
  assert.equal(nextVersion(tags, tags, "2.0.13").version, "2.0.13");
  assert.equal(nextVersion(tags, tags, "2.1.0").version, "2.1.0");
  assert.throws(() =>
    nextVersion(["desktop_v2.0.12-rc.1"], ["desktop_v2.0.12-rc.1"], "2.0.12"),
  );
  assert.throws(() => nextVersion(tags, [], "2.0.12"));
});

test("the train holds until a release with the quiet updater has rolled out", () => {
  assert.equal(QUIET_UPDATER, null);
  assert.deepEqual(rollout([{ version: "2.0.12", users: 186 }]), {
    open: false,
    reason: "QUIET_UPDATER names no release yet",
  });

  const users = (older, quiet, newer) => [
    { version: "2.0.12", users: older },
    { version: "2.0.14", users: quiet },
    { version: "2.0.15", users: newer },
  ];
  assert.deepEqual(rollout(users(60, 100, 40), "2.0.14"), {
    open: false,
    reason:
      "70% of 200 desktop users in the last 24 hours ran 2.0.14 or newer, short of 80%",
  });
  assert.deepEqual(rollout(users(40, 100, 60), "2.0.14"), {
    open: true,
    reason: "80% of 200 desktop users in the last 24 hours ran 2.0.14 or newer",
  });
  assert.deepEqual(rollout(users(0, 30, 10), "2.0.14"), {
    open: false,
    reason:
      "100% of 40 desktop users in the last 24 hours ran 2.0.14 or newer, fewer than the 50 users the measure needs",
  });
  assert.equal(rollout([], "2.0.14").open, false);
});

test("only feat, fix, perf and revert titles reach the notes", () => {
  assert.deepEqual(
    classify(
      "fix(desktop-gpui): let the title bar move the window on Windows (#8637)",
    ),
    {
      kind: "fix",
      pr: 8637,
      text: "Let the title bar move the window on Windows",
    },
  );
  assert.deepEqual(classify("feat!: add recap emails (#8545)"), {
    kind: "improvement",
    pr: 8545,
    text: "Add recap emails",
  });
  assert.equal(classify("perf: start faster.").text, "Start faster");
  assert.equal(classify("revert: drop the footer (#1)").kind, "fix");
  for (const subject of [
    "test(desktop-gpui): wait for the brief (#8627)",
    "chore(release): prepare desktop 2.0.12 (#8646)",
    "refactor: split the updater (#1)",
    "docs: explain the train (#2)",
    "ci: pin actions (#3)",
    "Merge branch main",
  ]) {
    assert.equal(classify(subject), null, subject);
  }
});

test("notes group improvements before fixes, link each PR and credit outside contributors", () => {
  const notes = renderNotes({
    date: "2026-12-10",
    repository: "fastrepl/anarlog",
    entries: [
      { kind: "fix", pr: 8637, text: "Let the title bar move the window" },
      {
        kind: "improvement",
        pr: 8545,
        text: "Add recap emails",
        contributor: "gabrielvaz",
      },
      { kind: "fix", pr: null, text: "Keep local models off the proxy" },
    ],
  });
  assert.equal(
    notes,
    [
      "---",
      'date: "2026-12-10"',
      'summary: "This release brings 1 improvement and 2 fixes."',
      "---",
      "",
      "## Improvements",
      "",
      "- Add recap emails ([#8545](https://github.com/fastrepl/anarlog/pull/8545)). Thanks [@gabrielvaz](https://github.com/gabrielvaz).",
      "",
      "## Fixes",
      "",
      "- Let the title bar move the window ([#8637](https://github.com/fastrepl/anarlog/pull/8637)).",
      "- Keep local models off the proxy.",
      "",
    ].join("\n"),
  );
});

test("the desktop paths cover what desktop CI builds on main", async () => {
  const workflow = await readFile(".github/workflows/desktop_ci.yaml", "utf8");
  const push = workflow
    .split("\n  push:\n")[1]
    .split("\n  pull_request:")[0]
    .split("\n    paths:\n")[1];
  const filtered = [...push.matchAll(/^ {6}- (.+)$/gm)]
    .map(([, path]) => path.replace(/\/\*\*$/, ""))
    .filter(
      (path) => !path.startsWith(".github/") && !path.endsWith(".test.mjs"),
    );
  assert.deepEqual([...filtered].sort(), [...DESKTOP_PATHS].sort());
});

function dryRunFilter(workflow, after = "") {
  const start = workflow.indexOf("jq -e \\", workflow.indexOf(after));
  const program = workflow.slice(
    workflow.indexOf("'\n", start) + 2,
    workflow.indexOf("' > /dev/null", start),
  );
  return (run, currentRunId) =>
    spawnSync(
      "jq",
      [
        "-e",
        "--arg",
        "repo",
        "fastrepl/anarlog",
        "--arg",
        "sha",
        "a".repeat(40),
        "--argjson",
        "run_id",
        String(run.id),
        "--argjson",
        "current_run_id",
        String(currentRunId),
        program,
      ],
      { input: JSON.stringify(run), encoding: "utf8" },
    ).status === 0;
}

const dryRun = (overrides) => ({
  id: 100,
  status: "completed",
  conclusion: "success",
  run_attempt: 1,
  event: "workflow_dispatch",
  head_sha: "a".repeat(40),
  path: ".github/workflows/desktop_cd.yaml",
  repository: { full_name: "fastrepl/anarlog" },
  head_repository: { full_name: "fastrepl/anarlog" },
  ...overrides,
});

for (const job of ["verify-windows-signature", "cn-publish"]) {
  test(`${job} takes a finished desktop_cd dry run or the release train run that calls it`, async () => {
    const accepts = dryRunFilter(
      await readFile(".github/workflows/desktop_publish.yaml", "utf8"),
      `\n  ${job}:\n`,
    );
    const train = {
      path: ".github/workflows/desktop_release_train.yaml",
      status: "in_progress",
      conclusion: null,
    };
    assert.ok(accepts(dryRun(), 999));
    assert.ok(accepts(dryRun(train), 100));
    assert.ok(!accepts(dryRun(train), 999), "another train run");
    assert.ok(
      !accepts(dryRun({ ...train, run_attempt: 2 }), 100),
      "a rerun train",
    );
    assert.ok(
      !accepts(dryRun({ status: "in_progress", conclusion: null }), 999),
    );
    assert.ok(!accepts(dryRun({ conclusion: "failure" }), 999));
    assert.ok(!accepts(dryRun({ run_attempt: 2 }), 999));
    assert.ok(!accepts(dryRun({ event: "push" }), 999));
    assert.ok(!accepts(dryRun({ head_sha: "b".repeat(40) }), 999));
    assert.ok(
      !accepts(dryRun({ path: ".github/workflows/desktop_ci.yaml" }), 100),
    );
  });
}

test("the GitHub release backfill takes a first-attempt train run that already finished", async () => {
  const accepts = dryRunFilter(
    await readFile(".github/workflows/desktop_github_release.yaml", "utf8"),
  );
  const train = {
    path: ".github/workflows/desktop_release_train.yaml",
    conclusion: "failure",
  };
  const running = { ...train, status: "in_progress", conclusion: null };
  assert.ok(accepts(dryRun(), 999));
  assert.ok(accepts(dryRun(train), 999));
  assert.ok(accepts(dryRun(running), 100), "the train run that calls it");
  assert.ok(!accepts(dryRun(running), 999), "another train still running");
  assert.ok(!accepts(dryRun({ ...train, run_attempt: 2 }), 999));
  assert.ok(!accepts(dryRun({ conclusion: "failure" }), 999));
});

// Splits a workflow into its jobs, and a job into its steps, by indentation.
function blocks(text, indent) {
  const marker = new RegExp(`^ {${indent}}(?:- |[\\w-]+:)`, "m");
  const parts = [];
  let rest = text;
  for (let match = marker.exec(rest); match; match = marker.exec(rest)) {
    const next = marker.exec(rest.slice(match.index + 1));
    const end = next ? match.index + 1 + next.index : rest.length;
    parts.push(rest.slice(match.index, end));
    rest = rest.slice(end);
  }
  return parts;
}

test("a dry run publishes nothing, pushes nothing and leaves APT and AUR alone", async () => {
  const publish = await readFile(
    ".github/workflows/desktop_publish.yaml",
    "utf8",
  );
  const jobs = blocks(publish.slice(publish.indexOf("\njobs:\n")), 2);
  const job = (name) => jobs.find((block) => block.startsWith(`  ${name}:`));
  const gated = (block) =>
    /^\s+(?:- )?if: \$\{\{ [^\n]*!inputs\.verify_only\b/m.test(block);

  const steps = blocks(job("cn-publish"), 6);
  const verify = steps.findIndex((step) =>
    step.includes("name: Download and verify GPUI candidate artifacts"),
  );
  assert.ok(verify > 0);
  assert.ok(steps.slice(0, verify + 1).every((step) => !gated(step)));
  const later = steps.slice(verify + 1);
  assert.ok(later.length >= 5);
  for (const step of later) assert.ok(gated(step), step.split("\n")[0]);
  for (const name of ["sentry-deploy", "github-release"]) {
    assert.ok(gated(job(name).split("\n    steps:")[0]), name);
  }

  const train = await readFile(
    ".github/workflows/desktop_release_train.yaml",
    "utf8",
  );
  const trainJobs = blocks(train.slice(train.indexOf("\njobs:\n")), 2);
  const trainJob = (name) =>
    trainJobs.find((block) => block.startsWith(`  ${name}:`));
  assert.match(trainJob("publish"), /verify_only: \$\{\{ inputs\.dry_run \}\}/);
  for (const name of ["changelog", "linux-packages"]) {
    assert.match(
      trainJob(name),
      /^ {4}if: \$\{\{ !inputs\.dry_run \}\}$/m,
      name,
    );
  }
  assert.match(trainJob("merge-linux-packages"), /needs: linux-packages/);
  assert.match(
    trainJob("plan"),
    /- id: push\n\s+if: \$\{\{ [^\n]*!inputs\.dry_run \}\}/,
  );
});

test("only the plan starts a release run that publishes", async () => {
  const train = await readFile(
    ".github/workflows/desktop_release_train.yaml",
    "utf8",
  );
  const check = blocks(train.slice(train.indexOf("\njobs:\n")), 2).find(
    (block) => block.startsWith("  check:"),
  );
  assert.match(check, /DRY_RUN: \$\{\{ inputs\.dry_run \}\}/);
  assert.match(
    check,
    /if \[\[ "\$DRY_RUN" != "true" && "\$GITHUB_TRIGGERING_ACTOR" != "github-actions\[bot\]" \]\]; then\n\s+echo "::error::[^\n]+\n\s+exit 1/,
  );
});
