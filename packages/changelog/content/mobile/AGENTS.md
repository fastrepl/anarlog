# Mobile release notes

Cover mobile user-facing changes for the requested version and audience. Use
iOS, Android, and watchOS sections for platform-specific behavior. Desktop
release notes and desktop version numbers do not establish mobile coverage.
Use the marketing version in `apps/mobile/release-version.json`; keep build
numbers/version codes separate. Notes include all changes since the preceding
stable mobile release.

Prepare `<version>.md` with `date` and plain-text `summary` before candidate
freeze. Follow the parent writing and contributor-credit instructions. Do not
invent historical notes or publication evidence.

## Publication record

Only after the exact build is available to its intended audience, create or
update the adjacent `<version>.json` record. An absent record keeps the notes
out of deployable website builds, including direct URLs and browser bundles.
A build, upload, or submission success is not availability. Mobile releases
ship publicly: verify App Store approval and release, or the Play production
rollout.

The record contains `version`, the full 40-character candidate `sourceSha`,
`channel: "stable"`, and a nonempty `availability` array. Each item contains:

- `platform`: `ios` or `android`, at most one entry per platform.
- `destination`: `app-store` or `play-production`.
- `build`: the exact iOS build number or Android version code, as a string.
- `publishedAt`: the verified availability time with timezone, in ISO 8601.
- `evidenceUrl`: an HTTPS link to the exact store/build/rollout evidence.

Record only available platforms. Add the second platform when it becomes
available, preserving the first platform's original publication time. Record
the actual destinations; never infer one platform's availability from the
other. The public changelog currently shows no destination labels, so the
record gates which notes publish. Build numbers, source SHA, and
private evidence links remain build-time data and are excluded from public
website bundles.

Merge the verified record and publish the website within the authorized mobile
release operation. Verify `/changelog/mobile/<version>/`, the Mobile filter,
and the combined feed.

Mobile has no beta channel. The `beta` channel and the `testflight`,
`play-internal`, and `play-beta` destinations exist only so historical records
(0.1.5, 0.1.8) still render; never create new ones. When a version with a
historical beta record ships publicly, replace its channel and availability
with the verified stable entries.
