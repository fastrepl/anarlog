import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

test("EAS iOS uploads the main app dSYM that Xcode generates after the Sentry build phase", (t) => {
  const root = mkdtempSync(join(tmpdir(), "anarlog-eas-success-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scripts = join(root, "apps/mobile/scripts");
  const build = join(root, "apps/mobile/ios/build");
  const dwarf = join(root, "archive/Anarlog.app.dSYM/Contents/Resources/DWARF");
  const log = join(root, "upload.log");
  mkdirSync(scripts, { recursive: true });
  mkdirSync(build, { recursive: true });
  mkdirSync(dwarf, { recursive: true });
  writeFileSync(join(dwarf, "Anarlog"), "dwarf");
  assert.equal(
    spawnSync(
      "zip",
      ["-qr", join(build, "Anarlog.app.dSYM.zip"), "Anarlog.app.dSYM"],
      {
        cwd: join(root, "archive"),
      },
    ).status,
    0,
  );
  copyFileSync(
    new URL("./eas-build-on-success.sh", import.meta.url),
    join(scripts, "hook.sh"),
  );
  const sentryCli = join(root, "sentry-cli");
  writeFileSync(
    sentryCli,
    '#!/bin/bash\nprintf "%s\\n" "$*" > "$ANARLOG_TEST_LOG"\ntest -s "$3/Anarlog.app.dSYM/Contents/Resources/DWARF/Anarlog" && echo found >> "$ANARLOG_TEST_LOG"\n',
    { mode: 0o755 },
  );
  const run = (env) =>
    spawnSync("bash", [join(scripts, "hook.sh")], {
      encoding: "utf8",
      env: {
        PATH: "/usr/bin:/bin",
        SENTRY_CLI_EXECUTABLE: sentryCli,
        ANARLOG_TEST_LOG: log,
        ...env,
      },
    });

  const skipped = run({ EAS_BUILD_PLATFORM: "ios" });
  assert.equal(skipped.status, 0, skipped.stderr);
  assert.equal(existsSync(log), false);

  const result = run({
    EAS_BUILD_PLATFORM: "ios",
    SENTRY_AUTH_TOKEN: "test-token",
  });
  assert.equal(result.status, 0, result.stderr);
  const [command, found] = readFileSync(log, "utf8").trim().split("\n");
  assert.match(command, /^debug-files upload \//);
  assert.equal(found, "found");
});
