# Desktop release procedures

Read this before dispatching desktop verification, builds, or publication. The
[release coordinator](../SKILL.md) owns scope, authorization, and completion.
Read [Release Docs](../../release-docs/SKILL.md) for the mandatory changelog
publication immediately after the app is published.

## Core Rule

Do not trigger a stable release from an unmerged branch. Complete the coordinator's release surface review and Release Docs' changelog gate, merge the required changes to `main`, then freeze the candidate and release that exact merged commit. New candidates use `main`; every verification, build, and publication run must execute at the recorded candidate SHA.

## Staging and Stable Operations

- Nightly publication is retired. Do not dispatch or recreate Nightly build,
  publication, or changelog workflows. Preserve historical immutable Nightly
  tags and existing installations' auth/share compatibility.
- Existing users and the main download remain on stable. Use signed staging
  artifacts from `desktop_cd.yaml` with `channel=staging` for candidate testing.
  Staging has a separate profile; do not reset or copy a user's live database
  merely to prepare a release.
- Ordinary stable releases ship on the [release train](#release-train). For a
  manual release, verify the exact candidate through
  required CI, staging checks, and final stable package checks. Disable automatic
  updates while testing and record results for affected behavior. Proceed with
  publication when the required technical release gates pass.
- One release owner records the candidate SHA, staging build/run, testing
  results, unresolved issues, and go/no-go decision in the release task. A
  serious regression postpones publication. Candidate fixes require renewed
  affected testing.
- Staging and stable are separate signed packages. Verify the final stable
  package's install/upgrade behavior before publication; do not present staging
  as byte-identical to stable.
- For an urgent stable hotfix, carry the minimal patch from the latest stable
  tag into main and verify it; do not bundle unrelated work.
- Shared APIs and synced data must stay compatible with existing stable clients.
  Keep schema changes additive and downgrade-safe (see root `AGENTS.md`),
  including compatibility with existing Nightly installations that share the
  stable database.

New releases use `CANDIDATE_REF=main`. Keep its head at the recorded candidate
through verification, build, and publish dispatches. Check every run's `headSha`;
if main advances, do not combine old build evidence with the new workflow SHA.
Select and verify a fresh candidate before continuing. Historical immutable
Nightly refs remain supported for their existing candidates only.

## Release Train

`desktop_release_train.yaml` releases stable on the cron in that file (00:00 and
12:00 UTC) under the release-train runbook John approved on 2026-12-09. The
manual procedure below remains for hotfixes and for anything the train skips.

- Until the quiet updater has rolled out, every run skips and releases stay
  manual. Once the first release with the quiet updater publishes, a pull request
  sets `QUIET_UPDATER` in `scripts/desktop-release-train.mjs` to its version.
  From then on a run goes ahead only when, of the desktop users Sentry release
  health counted in the last 24 hours (at least 50), 80% ran that version or a
  newer one. Releases before 2.0.11 report no release health and aren't counted.
- A scheduled run skips when no `feat`, `fix`, `perf` or `revert` commit touched
  the desktop paths in `scripts/desktop-release-train.mjs` since the newest
  published desktop release, or when main CI isn't green: the newest push run of
  `desktop_ci.yaml`, `cli_ci.yaml` and `api_ci.yaml` covering the commit. A
  failed first attempt gets one rerun of its failed jobs; a second failure skips.
- Otherwise it pushes `chore(release): prepare desktop <version>` to main with
  the next patch after the newest `desktop_v` tag (a tag whose publication
  failed is never reused) and notes generated from those commits' subjects (the
  squash-merged PR titles). A
  version main already prepares past the newest tag is kept, and so are its
  notes when a person wrote them. It then dispatches the release run on that
  commit.
- The release run calls `desktop_ci.yaml` with `rebuild_cloudsync=true` on the
  candidate and requires each of its jobs by name, builds staging and stable
  through `desktop_cd.yaml`, installs the stable installers on Windows, macOS
  and Linux with `desktop_install_smoke.yaml`, and only then publishes through
  `desktop_publish.yaml` with its own run as the dry run. A failed native job
  is not rerun; the next train tries again. It dispatches `web_cd.yaml` for the
  notes and opens and merges the APT and AUR pull request. Homebrew's autobump
  picks up the GitHub Release.
- `gh workflow run desktop_release_train.yaml --ref main -f dry_run=true` plans
  without pushing. It checks main CI only when the plan would release, so not
  while the rollout gate holds. Adding `-f version=<version main prepares>`
  skips the plan and runs the release run through every gate and
  `desktop_publish.yaml`'s checks with `verify_only`, then stops before the
  CrabNebula draft, the tag, the GitHub Release, the notes deploy and APT/AUR.
  Its stable build still records the Sentry release and uploads debug symbols,
  as any stable dry run does. Only the plan starts a release run that publishes;
  one a person dispatches must be a dry run.
- Hold it with `gh workflow disable desktop_release_train.yaml` and lift the hold
  with `gh workflow enable desktop_release_train.yaml`. A running train checks
  the hold again before it pushes to main and before it publishes. Never rerun a
  train run: publication accepts only first attempts, and the next train starts
  fresh.
- `desktop_release_watch.yaml` compares every release with the one before it in
  Sentry from six hours to a day after publication. On a regression it holds
  the train, tags the release `desktop_regressed_v<version>` so it isn't
  flagged again, and fails; the run summary lists the choices. When it can't
  read a release's health from Sentry, it holds the train and fails too. A
  person then fixes forward, lifts the hold, or pulls the release with
  `cn release purge fastrepl/anarlog <version> --channel stable`, which is
  irreversible and serves the previous release to updaters and CrabNebula
  downloads; the GitHub Release, APT, AUR and Homebrew keep the pulled version.
  The watch never changes the feed itself. The watch starts with the train:
  until `QUIET_UPDATER` names a release it skips, because it reads Sentry with a
  read-only token CI doesn't have yet. Granting CI that token is a prerequisite
  for setting `QUIET_UPDATER`.
- The Microsoft Store and mobile are not on the train.

## Release Workflow Requirements

The desktop path covers macOS, Windows, and Linux. Requested mobile distribution
follows the separate [mobile procedures](mobile.md).
The CloudSync vendor bundle is rebuilt from source and
cancellation-tested on every desktop lane: `rebuild-macos.sh` for Apple
Silicon and Intel, `rebuild-windows.sh` under UCRT64 in `windows_ci`, and
`rebuild-linux.sh` in `linux_ci` for x86_64 and aarch64. Each lane then runs
`cargo test -p cloudsync` and `cargo test -p db-core cloudsync::` against that
freshly built library, covering the stalled-network, logout, configuration
cleanup/init, worker-drain, and immediate-local-write cancellation gates.

The rebuild steps run on `workflow_dispatch` or a reusable caller with
`rebuild_cloudsync=true`, so a routine pull-request run does not prove them. Dispatch `desktop_ci.yaml` against the candidate SHA
and confirm the `cloudsync-windows-*` and `cloudsync-linux-*` artifacts before
treating a desktop lane as approved. Do not treat macOS artifacts or
Rust-only tests as cross-platform approval. Check the mobile coverage separately;
its current Android job does not provide the iOS cancellation-test coverage.

## Preflight

1. Inspect the workflow before assuming release behavior:

```bash
cat .github/workflows/desktop_cd.yaml
cat .github/workflows/desktop_ci.yaml
cat .github/workflows/desktop_publish.yaml
cat .github/workflows/desktop_store_publish.yaml
cat .github/workflows/cli_ci.yaml
cat .github/workflows/api_ci.yaml
cat .github/workflows/api_cd.yaml
cat .github/workflows/db_cd.yaml
cat .github/workflows/web_ci.yaml
cat .github/workflows/web_cd.yaml
```

2. Select the stable version using the coordinator's
   [desktop version policy](../SKILL.md#desktop-version-selection), then validate it:

```bash
VERSION=<version>
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
node scripts/release-version.mjs "$VERSION"
node scripts/release-version.mjs --check "$VERSION"
test -f "packages/changelog/content/desktop/$VERSION.md"
```

The user may supply a version; otherwise use the next patch after the latest
published stable desktop release. The workflow still requires the selected exact
stable semantic version to match `release-version.json` and a changelog file.
The version command also regenerates `apps/watch/apple/Version.xcconfig`;
commit both desktop version files with the release preparation changes. Expo
reads `apps/mobile/release-version.json`. A desktop bump does not change or
authorize mobile publication.

3. Identify the latest stable desktop tag and the commits that will ship:

```bash
gh release list --limit 20
gh api repos/fastrepl/anarlog/compare/<latest-desktop-tag>...main
git log --oneline <latest-desktop-tag>..<candidate-sha>
```

Verify the latest published, non-prerelease `desktop_v<semver>` tag through
GitHub. GitHub's compare file list can be truncated; use local history and diffs
for the complete changelog review. Use read-only `git` commands for inspection.
Use the `but` skill for local version control, and GitHub tools for PR metadata
and merges. Do not force-fetch tags or force-push to prepare a release.

## Merge to Main

Only after the changelog and required release surface updates are accurate and
validation passes:

1. Commit the changelog and surface updates in coherent commits.
2. Open or update their PRs.
3. Wait for CI and required review state to be clear.
4. Merge the release preparation PRs to `main`.
5. Verify `main` contains the changelog and all required surface updates.
6. Record the resulting `main` SHA as the candidate and use `CANDIDATE_REF=main`.
7. Complete required staging checks before building stable. Verify main still
   equals that SHA before every dispatch; an advanced head needs fresh candidate
   verification, not reuse of another commit's evidence.

If using GitButler, prefer:

```bash
but diff
but commit -b chore/release-changelog -m "Update desktop release changelog

Refresh the desktop changelog for the next stable release." <file-or-hunk-ids>
but pr new chore/release-changelog -t
```

Use actual IDs from `but diff` / `but status -fv`; do not invent IDs.

## Trigger Stable Release

Dispatch desktop, CLI, and API verification from the frozen main candidate, then identify each run
and verify `headSha` equals the recorded candidate before accepting any job.
Reuse an existing successful run only if it covers the exact SHA and all
required jobs; path-filtered or skipped jobs are not coverage:

```bash
CANDIDATE_REF=main
gh workflow run desktop_ci.yaml --ref "$CANDIDATE_REF"
gh workflow run cli_ci.yaml --ref "$CANDIDATE_REF"
gh workflow run api_ci.yaml --ref "$CANDIDATE_REF"
```

Verify every native job and the source-rebuilt CloudSync artifacts, including
both macOS architectures, Windows, and both Linux architectures. Pull-request
runs skip the desktop native jobs. Require both CLI jobs and the API job to pass
for this candidate as well. Keep the candidate fixed through publication.

After candidate verification, verify the candidate still equals main,
then build the stable candidate without publishing:

```bash
gh workflow run desktop_cd.yaml \
  --ref "$CANDIDATE_REF" \
  -f channel=stable \
  -f candidate_sha=<40-character-main-sha> \
  -f include_windows=true \
  -f include_linux=true \
  -f version=<version>
```

Watch the dry-run build:

```bash
gh run list --workflow desktop_cd.yaml --limit 5
gh run view <run-id> --json headSha,url
gh run watch <run-id>
```

The run's `headSha` must equal the recorded release-candidate SHA. A mismatch
blocks acceptance even if the workflow succeeds.

Do not use GitHub's rerun button for a failed stable candidate or optional
Linux audio QA run. Dispatch a fresh run instead; publication only accepts
first-attempt run IDs so evidence cannot be mixed across attempts.

The dry-run workflow must:

- use the selected exact stable version
- build both Apple Silicon and Intel macOS artifacts
- build the signed Windows and Linux artifacts for the same version and commit
- upload `desktop-gpui-provenance-stable-<version>-<sha>` and the platform artifacts on the workflow run without publishing to CrabNebula

Complete the final packaged CLI and stdio MCP checks on every shipped platform
through [Release CLI](../../release-cli/SKILL.md) and
[Release MCP](../../release-mcp/SKILL.md). Reuse their artifact evidence; a staging
package or developer binary is not evidence for the final stable package.

Before the desktop publish dispatch, finish the [Release API](../../release-api/SKILL.md) deploys
that the candidate depends on. Do not publish a client whose required server
behavior is still unavailable.

After the exact dry-run artifacts pass the required platform gates and the
candidate is still merged into main, publish only through the provenance
workflow.

```bash
gh workflow run desktop_publish.yaml \
  --ref "$CANDIDATE_REF" \
  -f version=<version> \
  -f candidate_sha=<40-character-main-sha> \
  -f dry_run_id=<dry-run-id> \
  -f include_windows=true \
  -f include_linux=true
```

Watch that workflow to completion. It must verify the dry-run run identity,
artifact hashes, updater signatures, Windows Authenticode signature, main ancestry,
and the immutable tag before publishing to CrabNebula (`fastrepl/anarlog`).
Its `github-release` job then runs `desktop_github_release.yaml`: it downloads
the published installers from CrabNebula, verifies each against the dry run's
provenance (size, SHA-256, and updater signature; DMGs have no updater signature),
and creates or updates the `desktop_v<version>` GitHub Release with the
installers under their legacy `anarlog-<os>-<arch>` names plus `.sha256`
sidecars. It marks the release Latest only when it is the highest stable
`desktop_v` release. Do not create or edit the GitHub Release by hand.

If that job fails, or a published version is missing its GitHub Release assets,
dispatch the same workflow from `main` with the version's publish inputs,
including its `include_linux` and `include_windows` values. It changes only the
GitHub Release and needs the dry run's provenance artifact, which
`desktop_cd.yaml` keeps for 30 days:

```bash
gh workflow run desktop_github_release.yaml \
  --ref main \
  -f version=<version> \
  -f candidate_sha=<40-character-main-sha> \
  -f dry_run_id=<dry-run-id> \
  -f include_linux=<publish-include-linux> \
  -f include_windows=<publish-include-windows>
```

As soon as CrabNebula publication succeeds, complete the publication
steps in [Release Docs](../../release-docs/SKILL.md). A successful desktop
publish job alone does not complete the release.

While the 1.4.36 Vercel bridge gate (`GPUI_BRIDGE_VERSION` in `apps/web/vercel-build-config.ts`)
controls cutover, `desktop_publish.yaml` intentionally leaves `fastrepl/hyprnote2` untouched
and does not publish Microsoft Store submissions automatically. Track any separate store
publication work explicitly.

After the stable GitHub Release `desktop_v<version>` is published, submit the same signed
Windows installer to the Microsoft Store. The workflow reads the release from CrabNebula
`fastrepl/anarlog` and checks its Authenticode signature before submitting:

```bash
gh workflow run desktop_store_publish.yaml \
  --ref main \
  -f version=<version> \
  -f candidate_sha=<40-character-main-sha> \
  -f submit_to_stores=true
```

Certification is asynchronous; check it with `desktop_store_status.yaml` and the submission ID
from the run log.

## Publish Linux Packages

APT (`https://anarlog.so/apt`) and the in-repo Arch PKGBUILD (`packaging/aur/anarlog-bin`)
serve the `.deb` assets of the GitHub Release `desktop_v<version>`. After publication, once
that release carries `anarlog-linux-x86_64.deb`, `anarlog-linux-aarch64.deb`, and their
`.sha256` sidecars, dispatch:

```bash
gh workflow run desktop_linux_packages.yaml --ref main -f version=<version>
```

The workflow refuses versions before 2.0.0 or older than the version APT already serves, and
fails when any of those assets is missing or does not match its sidecar. It
refreshes the PKGBUILD and `.SRCINFO`, regenerates and signs the APT metadata with the key
published in `apps/web/public/apt/anarlog-archive-keyring.asc`, verifies both signatures, and
opens a `chore/linux-packages-<version>` pull request. It never merges: review and merge that
pull request through the merge queue, which deploys `apps/web` through `web_ci.yaml`. After that
deployment succeeds, verify the live repository from an up-to-date `main` checkout:

```bash
node scripts/verify-apt-repository.mjs --version <version>
```
